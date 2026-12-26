//! `git rerere`: reuse recorded resolutions of conflicted merges, from upstream `builtin/rerere.c`.

use std::ffi::OsString;
use std::io::{self, Write as _};
use std::os::unix::ffi::OsStrExt as _;

use xgit_core::index::{FullIndex, Index};
use xgit_core::odb::Odb;
use xgit_core::pathspec::{Global, Magic, ParseFlags, ParseOptions, Pathspec};
use xgit_core::refs::Refs;
use xgit_core::rerere::{self, Flags};
use xgit_core::{Error, Result};

use crate::context::Context;
use crate::options::{Opt, Rules, Syntax};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Id {
    Autoupdate,
    SkipLocked,
}

static SYNTAX: Syntax<Id> = Syntax {
    usage: &["git rerere [clear | forget <pathspec>... | diff | status | remaining | gc]"],
    options: &[
        Opt::new(
            Id::Autoupdate,
            "",
            "rerere-autoupdate",
            "update the index with reused conflict resolution if possible",
        ),
        Opt::new(Id::SkipLocked, "", "skip-locked", "skip gc while another process holds the lock").hidden(),
    ],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let parsed = SYNTAX.parse(&context.environment, arguments)?;
    let mut autoupdate: Option<bool> = None;
    let mut skip_locked = false;
    for event in &parsed.events {
        match event.id {
            Id::Autoupdate => autoupdate = Some(!event.negated),
            Id::SkipLocked => skip_locked = !event.negated,
        }
    }
    if skip_locked && parsed.arguments.first().is_none_or(|argument| argument != "gc") {
        return Err(Error::Fatal(b"the option '--skip-locked' requires 'gc'".to_vec()));
    }
    let repository = context.repository()?;
    let prefix = context.follow_setup(&repository)?;
    let prefix_bytes = prefix.as_bytes().to_vec();
    let directory = context.directory()?.to_owned();
    let mut err = io::stderr().lock();
    let command = parsed.arguments.first().and_then(|argument| argument.to_str()).unwrap_or("");
    match (parsed.arguments.is_empty(), command) {
        (true, _) => {
            let refs = Refs::open(&repository)?;
            let odb = Odb::open(&repository, &context.environment, &directory, &refs)?;
            let index_path = Index::path(&repository, &context.environment, &directory);
            let mut index =
                Index::read_with_sparsity(&repository, &context.environment, &odb, &index_path, FullIndex::Required)?;
            let flags = Flags { autoupdate, readonly: false, nowait: false };
            let result = rerere::repo_rerere(
                &repository,
                &context.environment,
                &odb,
                &mut index,
                &directory,
                flags,
                &mut err,
            );
            let _ = odb.notices().write_to(&mut err);
            result?;
        }
        (false, "forget") => {
            if parsed.arguments.len() < 2 {
                let _ = err.write_all(b"warning: 'git rerere forget' without paths is deprecated\n");
            }
            let byte_arguments: Vec<&[u8]> = parsed.arguments[1..].iter().map(|a| a.as_bytes()).collect();
            let globals = Global::from_environment(&context.environment)?;
            let parse_options = ParseOptions {
                flags: ParseFlags { prefer_cwd: true, ..ParseFlags::default() },
                globals,
                prefix: if prefix_bytes.is_empty() { None } else { Some(&prefix_bytes) },
                work_tree: repository.work_tree.as_deref(),
                git_dir: Some(repository.git_dir.as_path()),
            };
            let pathspec = Pathspec::parse(&parse_options, Magic::NONE, &byte_arguments)?;
            let refs = Refs::open(&repository)?;
            let odb = Odb::open(&repository, &context.environment, &directory, &refs)?;
            let index_path = Index::path(&repository, &context.environment, &directory);
            let mut index =
                Index::read_with_sparsity(&repository, &context.environment, &odb, &index_path, FullIndex::Required)?;
            let result = rerere::rerere_forget(
                &repository,
                &context.environment,
                &odb,
                &mut index,
                &pathspec,
                &mut err,
            );
            let _ = odb.notices().write_to(&mut err);
            result?;
        }
        (false, "clear") => rerere::rerere_clear(&repository, &mut err)?,
        (false, "gc") => rerere::rerere_gc(&repository, skip_locked, &mut err)?,
        (false, "status") => {
            let flags = Flags { autoupdate, readonly: true, nowait: false };
            rerere::status(&repository, flags, context.out, &mut err)?;
        }
        (false, "remaining") => {
            let refs = Refs::open(&repository)?;
            let odb = Odb::open(&repository, &context.environment, &directory, &refs)?;
            let index_path = Index::path(&repository, &context.environment, &directory);
            let index =
                Index::read_with_sparsity(&repository, &context.environment, &odb, &index_path, FullIndex::Required)?;
            let result = rerere::remaining(&repository, &context.environment, &index, context.out, &mut err);
            let _ = odb.notices().write_to(&mut err);
            result?;
        }
        (false, "diff") => {
            let flags = Flags { autoupdate, readonly: true, nowait: false };
            rerere::diff(&repository, flags, context.out, &mut err)?;
        }
        _ => return Err(SYNTAX.misuse(None)),
    }
    Ok(0)
}
