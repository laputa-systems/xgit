//! `git read-tree`: read tree information into the index.
//!
//! Ported from upstream `builtin/read-tree.c`, `unpack-trees.c` and `unpack-trees.h`.

use std::ffi::{OsStr, OsString};
use std::io;
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;

use xgit_core::cache_tree::{self, Answer, WriteFlags};
use xgit_core::index::{Index, Settings, WritePolicy, Worktree};
use xgit_core::lockfile::Lock;
use xgit_core::loose;
use xgit_core::object::ObjectKind;
use xgit_core::object_name::{Answer as NameAnswer, ObjectNames, Options as NameOptions};
use xgit_core::odb::{Notices, Odb};
use xgit_core::oid::Oid;
use xgit_core::refs::Refs;
use xgit_core::unpack_trees::{Merge, Reset, UnpackOptions, unpack_trees};
use xgit_core::{Error, Result};

use crate::context::Context;
use crate::options::{Event, Opt, Rules, Syntax};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Id {
    SuperPrefix,
    IndexOutput,
    Empty,
    Verbose,
    Merge,
    Trivial,
    Aggressive,
    Reset,
    Prefix,
    Update,
    ExcludePerDirectory,
    IndexOnly,
    DryRun,
    NoSparseCheckout,
    DebugUnpack,
    RecurseSubmodules,
    Quiet,
}

static SYNTAX: Syntax<Id> = Syntax {
    usage: &[
        "git read-tree [(-m [--trivial] [--aggressive] | --reset | --prefix=<prefix>)\n\
              [-u | -i]] [--index-output=<file>] [--no-sparse-checkout]\n\
              (--empty | <tree-ish1> [<tree-ish2> [<tree-ish3>]])",
    ],
    options: &[
        Opt::new(Id::SuperPrefix, "", "super-prefix", "prepend <prefix> to paths").takes("prefix").no_negation().hidden(),
        Opt::new(Id::IndexOutput, "", "index-output", "write resulting index to <file>")
            .takes("file")
            .no_negation(),
        Opt::new(Id::Empty, "", "empty", "only empty the index"),
        Opt::new(Id::Verbose, "v", "verbose", "be verbose"),
        Opt::group(Id::Merge, "Merging"),
        Opt::new(Id::Merge, "m", "", "perform a merge in addition to a read"),
        Opt::new(Id::Trivial, "", "trivial", "3-way merge if no file level merging required"),
        Opt::new(Id::Aggressive, "", "aggressive", "3-way merge in presence of adds and removes"),
        Opt::new(Id::Reset, "", "reset", "same as -m, but discard unmerged entries"),
        Opt::new(Id::Prefix, "", "prefix", "read the tree into the index under <subdirectory>/")
            .takes("<subdirectory>/")
            .no_negation(),
        Opt::new(Id::Update, "u", "", "update working tree with merge result"),
        Opt::new(
            Id::ExcludePerDirectory,
            "",
            "exclude-per-directory",
            "allow explicitly ignored files to be overwritten",
        )
        .takes("gitignore")
        .no_negation(),
        Opt::new(Id::IndexOnly, "i", "", "don't check the working tree after merging"),
        Opt::new(Id::DryRun, "n", "dry-run", "don't update the index or the work tree"),
        Opt::new(
            Id::NoSparseCheckout,
            "",
            "no-sparse-checkout",
            "skip applying sparse checkout filter",
        ),
        Opt::new(Id::DebugUnpack, "", "debug-unpack", "debug unpack-trees"),
        Opt::new(
            Id::RecurseSubmodules,
            "",
            "recurse-submodules",
            "control recursive updating of submodules",
        )
        .may_take("checkout"),
        Opt::new(Id::Quiet, "q", "quiet", "suppress feedback messages"),
    ],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

#[derive(Default)]
struct Options {
    index_output: Option<OsString>,
    empty: bool,
    verbose: bool,
    merge: bool,
    trivial: bool,
    aggressive: bool,
    reset: bool,
    prefix: Option<Vec<u8>>,
    update: bool,
    exclude_per_directory: Option<Vec<u8>>,
    index_only: bool,
    dry_run: bool,
    no_sparse_checkout: bool,
    debug_unpack: bool,
    recurse_submodules: Option<Option<Vec<u8>>>,
    quiet: bool,
    super_prefix: Option<Vec<u8>>,
}

impl Options {
    fn apply(&mut self, event: Event<Id>) -> Result<()> {
        let on = !event.negated;
        match event.id {
            Id::SuperPrefix => {
                if on {
                    self.super_prefix = Some(
                        event.value.as_deref().map(OsStr::as_bytes).unwrap_or_default().to_vec(),
                    );
                }
            }
            Id::IndexOutput => {
                self.index_output = if on { event.value.clone() } else { None };
            }
            Id::Empty => self.empty = on,
            Id::Verbose => self.verbose = on,
            Id::Merge => self.merge = on,
            Id::Trivial => self.trivial = on,
            Id::Aggressive => self.aggressive = on,
            Id::Reset => self.reset = on,
            Id::Prefix => {
                self.prefix = if on {
                    Some(event.value.as_deref().map(OsStr::as_bytes).unwrap_or_default().to_vec())
                } else {
                    None
                };
            }
            Id::Update => self.update = on,
            Id::ExcludePerDirectory => {
                let value = event.value.as_deref().map(OsStr::as_bytes).unwrap_or_default();
                if !self.update {
                    return Err(Error::fatal("--exclude-per-directory is meaningless unless -u"));
                }
                if value != b".gitignore" {
                    return Err(Error::fatal("--exclude-per-directory argument must be .gitignore"));
                }
                self.exclude_per_directory = Some(value.to_vec());
            }
            Id::IndexOnly => self.index_only = on,
            Id::DryRun => self.dry_run = on,
            Id::NoSparseCheckout => self.no_sparse_checkout = on,
            Id::DebugUnpack => self.debug_unpack = on,
            Id::RecurseSubmodules => {
                self.recurse_submodules = if on {
                    Some(event.value.as_deref().map(|value| value.as_bytes().to_vec()))
                } else {
                    None
                };
            }
            Id::Quiet => self.quiet = on,
        }
        Ok(())
    }
}

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let repository = context.repository()?;
    let original_directory = context.directory()?.to_owned();
    let index_path = Index::path(&repository, &context.environment, &original_directory);
    let refs = Refs::open(&repository)?;
    let odb = Odb::open(&repository, &context.environment, &original_directory, &refs)?;
    let result = read_tree(context, &repository, &refs, &odb, &index_path, arguments);
    let _ = odb.notices().write_to(&mut io::stderr().lock());
    result
}

fn read_tree(
    context: &mut Context<'_>,
    repository: &xgit_core::repository::Repository,
    refs: &Refs,
    odb: &Odb,
    index_path: &Path,
    arguments: &[OsString],
) -> Result<u8> {
    let parsed = SYNTAX.parse(&context.environment, arguments)?;
    let mut options = Options::default();
    for event in &parsed.events {
        options.apply(event.clone())?;
    }
    let prefix_set = usize::from(options.prefix.is_some());
    if 1 < usize::from(options.merge) + usize::from(options.reset) + prefix_set {
        return Err(Error::fatal("Which one? -m, --reset, or --prefix?"));
    }
    if options.prefix.as_deref().is_some_and(|prefix| prefix.first() == Some(&b'/')) {
        return Err(Error::fatal("Invalid prefix, prefix cannot start with '/'"));
    }
    if options.prefix.is_some() && options.update {
        // prefix merges have no worktree update in read-tree itself; upstream accepts -u.
    }

    let names = ObjectNames::new(repository, &context.environment, context.directory()?, refs, odb);
    let mut trees: Vec<Oid> = Vec::new();
    for argument in &parsed.arguments {
        let bytes = argument.as_bytes();
        let oid = match names.resolve(
            bytes,
            &NameOptions { any_hash: true, ..NameOptions::default() },
        )? {
            NameAnswer::Found(named) => named.oid,
            _ => return Err(Error::fatal(format!("Not a valid object name {}", String::from_utf8_lossy(bytes)))),
        };
        if trees.len() >= xgit_core::unpack_trees::MAX_UNPACK_TREES {
            return Err(Error::fatal(format!(
                "I cannot read more than {} trees",
                xgit_core::unpack_trees::MAX_UNPACK_TREES
            )));
        }
        let Some((_tree_oid, _object)) = odb.read_peeled(&oid, ObjectKind::Tree)? else {
            return Err(Error::fatal(format!(
                "failed to unpack tree object {}",
                String::from_utf8_lossy(bytes)
            )));
        };
        trees.push(oid);
    }
    if trees.is_empty() && !options.empty && !options.merge {
        odb.notices().warning(
            "read-tree: emptying the index with no arguments is deprecated; use --empty",
        );
    } else if !trees.is_empty() && options.empty {
        return Err(Error::fatal("passing trees as arguments contradicts --empty"));
    }
    if options.index_only && options.update {
        return Err(Error::fatal("-u and -i at the same time makes no sense"));
    }
    if (options.update || options.index_only) && !options.merge && !options.reset && options.prefix.is_none() {
        let flag = if options.update { "-u" } else { "-i" };
        return Err(Error::fatal(format!("{flag} is meaningless without -m, --reset, or --prefix")));
    }
    if options.merge && !options.index_only || options.reset && options.update || options.prefix.is_some() && options.update {
        if options.merge && !options.index_only {
            context.enter_work_tree(repository)?;
        }
    }
    if options.recurse_submodules == Some(None) {
        return Err(Error::unsupported("--recurse-submodules without a value"));
    }
    if let Some(Some(value)) = &options.recurse_submodules
        && value != b"checkout"
        && value != b"no"
    {
        return Err(Error::unsupported("--recurse-submodules value"));
    }

    let hold_worktree = options.merge || options.reset || options.prefix.is_some();
    let mut stage = 0_u32;
    let mut merge = options.merge || options.reset || options.prefix.is_some();
    if hold_worktree {
        let mut index = Index::read(index_path, odb.hash(), odb.notices())?;
        let has_unmerged = index.entries().iter().any(|entry| entry.stage != xgit_core::index::Stage::Merged);
        if has_unmerged && (options.prefix.is_some() || options.merge) {
            return Err(Error::fatal("You need to resolve your current index first"));
        }
        stage = 1;
        if options.reset {
            merge = true;
        }
        let prefix = context.directory()?.to_owned();
        let prefix_os = repository.prefix(prefix.as_path()).unwrap_or_default();
        let policy = WritePolicy::load(repository, &context.environment, &prefix_os, &Notices::default())?;
        let lock = Lock::acquire(index_path, policy.lock_options())?;
        policy.prepare(&mut index)?;
        let worktree = Worktree::open(repository, &context.environment, odb)?;
        let settings = Settings::from_config(&repository.config)?;
        let initial_checkout = index.entries().is_empty();
        for _tree in &trees {
            stage += 1;
        }
        let kind = if !merge {
            Merge::None
        } else if stage <= 1 {
            return Err(Error::fatal("you must specify at least one tree to merge"));
        } else if stage == 2 {
            if options.prefix.is_some() {
                Merge::Bind
            } else {
                Merge::OneWay
            }
        } else if stage == 3 {
            Merge::TwoWay
        } else {
            Merge::ThreeWay
        };
        let head_idx = if stage >= 4 { (stage - 2) as i32 } else { 1 };
        let unpack_options = UnpackOptions {
            merge,
            update: options.update,
            preserve_ignored: options.update && !options.reset,
            clone: false,
            index_only: options.index_only,
            trivial_merges_only: options.trivial,
            verbose_update: options.verbose,
            aggressive: options.aggressive,
            skip_unmerged: false,
            initial_checkout,
            diff_index_cached: false,
            skip_sparse_checkout: options.no_sparse_checkout,
            quiet: options.quiet,
            exiting_early: false,
            dry_run: options.dry_run,
            skip_cache_tree_update: trees.len() == 1 && options.prefix.is_none(),
            reset: if options.reset { Reset::OverwriteUntracked } else { Reset::None },
            prefix: options.prefix.clone(),
            head_idx,
            kind,
        };
        index.clear_resolve_undo();
        unpack_trees(odb, &mut index, &trees, &unpack_options, &settings)?;
        if options.debug_unpack || options.dry_run {
            return Ok(0);
        }
        if trees.len() == 1 && options.prefix.is_none() {
            let writer = loose::Writer::open(odb, &repository.config, &context.environment)?;
            let flags = WriteFlags { missing_ok: true, ..WriteFlags::default() };
            match cache_tree::write_tree(&mut index, odb, &writer, flags, None)? {
                Answer::Tree(_) => {}
                Answer::UnmergedIndex => return Err(Error::fatal("unable to write new index file")),
                Answer::PrefixNotFound => return Err(Error::fatal("unable to write new index file")),
            }
        }
        index.write(lock, &policy, &worktree, odb.notices(), || {
            Error::fatal("unable to write new index file")
        })?;
        return Ok(0);
    }
    let _ = (merge, stage);
    let _ = options.index_output;
    let _ = options.super_prefix;
    let mut index = Index::read(index_path, odb.hash(), odb.notices())?;
    let index_prefix = repository.prefix(context.directory()?).unwrap_or_default();
    let policy = WritePolicy::load(repository, &context.environment, &index_prefix, &Notices::default())?;
    let lock = Lock::acquire(index_path, policy.lock_options())?;
    policy.prepare(&mut index)?;
    let worktree = Worktree::open(repository, &context.environment, odb)?;
    let settings = Settings::from_config(&repository.config)?;
    let unpack_options = UnpackOptions {
        dry_run: options.dry_run,
        quiet: options.quiet,
        verbose_update: options.verbose,
        skip_sparse_checkout: options.no_sparse_checkout,
        ..UnpackOptions::default()
    };
    index.clear_resolve_undo();
    unpack_trees(odb, &mut index, &trees, &unpack_options, &settings)?;
    if options.debug_unpack || options.dry_run {
        return Ok(0);
    }
    if trees.len() == 1 {
        let writer = loose::Writer::open(odb, &repository.config, &context.environment)?;
        let flags = WriteFlags { missing_ok: true, ..WriteFlags::default() };
        let _ = cache_tree::write_tree(&mut index, odb, &writer, flags, None)?;
    }
    index.write(lock, &policy, &worktree, odb.notices(), || {
        Error::fatal("unable to write new index file")
    })?;
    Ok(0)
}
