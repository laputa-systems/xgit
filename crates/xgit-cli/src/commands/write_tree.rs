//! `git write-tree`: create a tree object from the current index.

use std::ffi::{OsStr, OsString};
use std::io;
use std::os::unix::ffi::OsStrExt as _;

use xgit_core::cache_tree::{self, Answer, WriteFlags};
use xgit_core::error::message;
use xgit_core::index::{Index, WritePolicy, Worktree};
use xgit_core::lockfile::Lock;
use xgit_core::loose;
use xgit_core::odb::{Notices, Odb};
use xgit_core::refs::Refs;
use xgit_core::{Error, Result};

use crate::context::Context;
use crate::options::{Opt, Rules, Syntax};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Id {
    MissingOk,
    Prefix,
    IgnoreCacheTree,
}

static SYNTAX: Syntax<Id> = Syntax {
    usage: &["git write-tree [--missing-ok] [--prefix=<prefix>/]"],
    options: &[
        Opt::new(Id::MissingOk, "", "missing-ok", "allow missing objects"),
        Opt::new(Id::Prefix, "", "prefix", "write tree object for a subdirectory <prefix>")
            .takes("<prefix>/"),
        Opt::new(Id::IgnoreCacheTree, "", "ignore-cache-tree", "only useful for debugging").hidden(),
    ],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let parsed = SYNTAX.parse(&context.environment, arguments)?;
    let mut flags = WriteFlags::default();
    let mut prefix: Option<Vec<u8>> = None;
    for event in &parsed.events {
        match event.id {
            Id::MissingOk => flags.missing_ok = !event.negated,
            Id::IgnoreCacheTree => flags.ignore_cache_tree = !event.negated,
            Id::Prefix => {
                prefix = if event.negated {
                    None
                } else {
                    Some(event.value.as_deref().map(OsStr::as_bytes).unwrap_or_default().to_vec())
                };
            }
        }
    }
    let repository = context.repository()?;
    let directory = context.directory()?.to_owned();
    let directory = directory.as_path();
    let environment = &context.environment;
    let refs = Refs::open(&repository)?;
    let odb = Odb::open(&repository, environment, directory, &refs)?;
    let writer = loose::Writer::open(&odb, &repository.config, environment)?;
    let worktree = Worktree::open(&repository, environment, &odb)?;
    let start = repository.prefix(directory).unwrap_or_default();
    let policy = WritePolicy::load(&repository, environment, &start, &Notices::default())?;
    let path = Index::path(&repository, environment, directory);
    let lock = Lock::try_acquire(&path, policy.lock_options()).ok();
    let mut index = match Index::read_with_sparsity(
        &repository,
        environment,
        &odb,
        &path,
        xgit_core::index::FullIndex::NotRequired,
    ) {
        Ok(index) => index,
        Err(error) => {
            flush(&odb);
            return Err(error);
        }
    };
    let is_writable = policy.prepare(&mut index).is_ok();
    index.forget_changes();
    let answer = cache_tree::write_tree(&mut index, &odb, &writer, flags, prefix.as_deref());
    // The trees are written; without the stored cache tree a later command only does more work.
    if let Some(lock) = lock.filter(|_| is_writable && index.is_changed()) {
        let _ = index.write(lock, &policy, &worktree, odb.notices(), || Error::Status(1));
    }
    flush(&odb);
    match answer? {
        Answer::Tree(oid) => {
            let mut line = oid.to_string().into_bytes();
            line.push(b'\n');
            context.write(&line)?;
            Ok(0)
        }
        Answer::UnmergedIndex => Err(Error::fatal("git-write-tree: error building trees")),
        Answer::PrefixNotFound => {
            let prefix = prefix.unwrap_or_default();
            Err(Error::Fatal(message([
                &"git-write-tree: prefix " as _,
                &prefix as _,
                &" not found" as _,
            ])))
        }
    }
}

fn flush(odb: &Odb) {
    let _ = odb.notices().write_to(&mut io::stderr().lock());
}
