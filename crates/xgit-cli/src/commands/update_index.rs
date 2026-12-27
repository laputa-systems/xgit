//! `git update-index`: change entries of the index from files or from given objects.

use std::ffi::OsString;
use std::fs::{self, Metadata};
use std::io::{self, BufRead as _, Write as _};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};

use xgit_core::number;
use xgit_core::error::{errno_text, message};
use xgit_core::index::{
    AddOptions, Entry, Flag, Index, Reason, RefreshOptions, Stage, Storage, Trust, Worktree, WritePolicy, entry_mode,
    is_missing, verify_path,
};
use xgit_core::lockfile::Lock;
use xgit_core::odb::{Notice, Notices, Odb};
use xgit_core::oid::{HashKind, Oid};
use xgit_core::path;
use xgit_core::pathspec::{Global, Magic, ParseFlags, ParseOptions, Pathspec};
use xgit_core::quote;
use xgit_core::refs::{Refs, Resolution};
use xgit_core::repository::Repository;
use xgit_core::tree::{self, Mode};
use xgit_core::{Error, Result};

use crate::context::Context;
use crate::options::{self, Event, Opt, Rules, Step, Steps, Syntax};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Id {
    Quiet,
    IgnoreSubmodules,
    Add,
    Replace,
    Remove,
    Unmerged,
    Refresh,
    ReallyRefresh,
    Cacheinfo,
    Chmod,
    AssumeUnchanged,
    NoAssumeUnchanged,
    SkipWorktree,
    NoSkipWorktree,
    IgnoreSkipWorktreeEntries,
    InfoOnly,
    ForceRemove,
    NullTerminated,
    Stdin,
    IndexInfo,
    Unresolve,
    Again,
    IgnoreMissing,
    Verbose,
    ClearResolveUndo,
    IndexVersion,
    ShowIndexVersion,
    SplitIndex,
    UntrackedCache,
    TestUntrackedCache,
    ForceUntrackedCache,
    ForceWriteIndex,
    Fsmonitor,
    FsmonitorValid,
    NoFsmonitorValid,
}

static SYNTAX: Syntax<Id> = Syntax {
    usage: &["git update-index [<options>] [--] [<file>...]"],
    options: &[
        Opt::new(Id::Quiet, "q", "", "continue refresh even when index needs update"),
        Opt::new(Id::IgnoreSubmodules, "", "ignore-submodules", "refresh: ignore submodules"),
        Opt::new(Id::Add, "", "add", "do not ignore new files"),
        Opt::new(Id::Replace, "", "replace", "let files replace directories and vice-versa"),
        Opt::new(Id::Remove, "", "remove", "notice files missing from worktree"),
        Opt::new(Id::Unmerged, "", "unmerged", "refresh even if index contains unmerged entries"),
        Opt::new(Id::Refresh, "", "refresh", "refresh stat information").no_negation(),
        Opt::new(Id::ReallyRefresh, "", "really-refresh", "like --refresh, but ignore assume-unchanged setting")
            .no_negation(),
        Opt::new(Id::Cacheinfo, "", "cacheinfo", "add the specified entry to the index")
            .shows("<mode>,<object>,<path>")
            .no_negation(),
        Opt::new(Id::Chmod, "", "chmod", "override the executable bit of the listed files")
            .takes("(+|-)x")
            .no_negation(),
        Opt::new(Id::AssumeUnchanged, "", "assume-unchanged", "mark files as \"not changing\"")
            .no_negation(),
        Opt::new(Id::NoAssumeUnchanged, "", "no-assume-unchanged", "clear assumed-unchanged bit")
            .no_negation(),
        Opt::new(Id::SkipWorktree, "", "skip-worktree", "mark files as \"index-only\"").no_negation(),
        Opt::new(Id::NoSkipWorktree, "", "no-skip-worktree", "clear skip-worktree bit").no_negation(),
        Opt::new(
            Id::IgnoreSkipWorktreeEntries,
            "",
            "ignore-skip-worktree-entries",
            "do not touch index-only entries",
        ),
        Opt::new(Id::InfoOnly, "", "info-only", "add to index only; do not add content to object database"),
        Opt::new(Id::ForceRemove, "", "force-remove", "remove named paths even if present in worktree"),
        Opt::new(Id::NullTerminated, "z", "", "with --stdin: input lines are terminated by null bytes"),
        Opt::new(Id::Stdin, "", "stdin", "read list of paths to be updated from standard input")
            .no_negation(),
        Opt::new(Id::IndexInfo, "", "index-info", "add entries from standard input to the index")
            .no_negation(),
        Opt::new(Id::Unresolve, "", "unresolve", "repopulate stages #2 and #3 for the listed paths")
            .no_negation(),
        Opt::new(Id::Again, "g", "again", "only update entries that differ from HEAD").no_negation(),
        Opt::new(Id::IgnoreMissing, "", "ignore-missing", "ignore files missing from worktree"),
        Opt::new(Id::Verbose, "", "verbose", "report actions to standard output"),
        Opt::new(Id::ClearResolveUndo, "", "clear-resolve-undo", "(for porcelains) forget saved unresolved conflicts")
            .no_negation(),
        Opt::new(Id::IndexVersion, "", "index-version", "write index in this format").takes("n"),
        Opt::new(Id::ShowIndexVersion, "", "show-index-version", "report on-disk index format version"),
        Opt::new(Id::SplitIndex, "", "split-index", "enable or disable split index"),
        Opt::new(Id::UntrackedCache, "", "untracked-cache", "enable/disable untracked cache"),
        Opt::new(Id::TestUntrackedCache, "", "test-untracked-cache", "test if the filesystem supports untracked cache"),
        Opt::new(
            Id::ForceUntrackedCache,
            "",
            "force-untracked-cache",
            "enable untracked cache without testing the filesystem",
        ),
        Opt::new(Id::ForceWriteIndex, "", "force-write-index", "write out the index even if is not flagged as changed"),
        Opt::new(Id::Fsmonitor, "", "fsmonitor", "enable or disable file system monitor"),
        Opt::new(Id::FsmonitorValid, "", "fsmonitor-valid", "mark files as fsmonitor valid").no_negation(),
        Opt::new(Id::NoFsmonitorValid, "", "no-fsmonitor-valid", "clear fsmonitor valid bit").no_negation(),
    ],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    if arguments.len() == 1 && (arguments[0] == "-h" || arguments[0] == "--help-all") {
        SYNTAX.parse(&context.environment, arguments)?;
    }
    let repository = context.repository()?;
    let refs = Refs::open(&repository)?;
    let odb = Odb::open(&repository, &context.environment, context.directory()?, &refs)?;
    let result = update(context, &repository, &refs, &odb, arguments);
    flush(odb.notices());
    result
}

fn update(
    context: &mut Context<'_>,
    repository: &Repository,
    refs: &Refs,
    odb: &Odb,
    arguments: &[OsString],
) -> Result<u8> {
    let mut steps = SYNTAX.steps(&context.environment, arguments)?;
    refuse_missing_features(SYNTAX.steps(&context.environment, arguments)?, odb.hash())?;
    let worktree = Worktree::open(repository, &context.environment, odb)?;
    // The worktree has already warned about the settings that both read.
    let prefix = repository.prefix(context.directory()?).unwrap_or_default();
    let policy = WritePolicy::load(repository, &context.environment, &prefix, &Notices::default())?;
    let path = Index::path(repository, &context.environment, context.directory()?);
    // A held lock matters only if there is something to write, but then the index that was read
    // may be out of date, so the lock is not tried again.
    let lock = Lock::acquire(&path, policy.lock_options());
    let mut index = Index::read_with_sparsity(
        repository,
        &context.environment,
        odb,
        &path,
        xgit_core::index::FullIndex::NotRequired,
    )?;
    index.mark_skip_worktree_updated();
    policy.prepare(&mut index)?;
    worktree.begin_transaction()?;
    let mut command = Command {
        context,
        repository,
        refs,
        odb,
        worktree: &worktree,
        index,
        prefix: prefix.as_bytes().to_vec(),
        in_work_tree: false,
        add: AddOptions::default(),
        remove: false,
        info_only: false,
        force_remove: false,
        ignore_skip_worktree: false,
        verbose: false,
        mark_valid: None,
        mark_skip_worktree: None,
        executable: None,
        has_errors: false,
        exit_status: None,
    };
    let last = match command.follow(&mut steps) {
        Ok(last) => last,
        Err(error) => {
            worktree.abort_transaction();
            return Err(error);
        }
    };
    worktree.commit_transaction()?;
    if let Some(status) = command.exit_status {
        return Ok(status);
    }

    if command.index.is_changed() || last.force_write {
        let lock = match lock {
            Err(_) if last.refresh_is_quiet => return Err(Error::Status(128)),
            lock => lock?,
        };
        let unwritten = || Error::fatal("Unable to write new index file");
        command.index.write(lock, &policy, &worktree, odb.notices(), unwritten)?;
    }
    Ok(u8::from(command.has_errors))
}

/// Finds an option that xgit does not have before anything is written for the words before it.
/// Mistakes are left for the real pass to report.
fn refuse_missing_features(mut steps: Steps<'_, Id>, hash: HashKind) -> Result<()> {
    while let Ok(Some(step)) = steps.step() {
        let Step::Option(event) = step else { continue };
        let what = match event.id {
            Id::Cacheinfo => {
                let is_joined = steps.rest().first().is_some_and(|word| joined_cacheinfo(word.as_bytes(), hash).is_some());
                steps.take(if is_joined { 1 } else { 3 });
                continue;
            }
            Id::Unresolve | Id::Again => break,
            Id::FsmonitorValid | Id::NoFsmonitorValid => "--fsmonitor-valid",
            _ => continue,
        };
        return Err(Error::unsupported(format!("update-index {what}")));
    }
    Ok(())
}

/// `core.untrackedCache` as a boolean; "keep" and other values are neither true nor false.
fn untracked_cache_configured(repository: &Repository) -> Option<bool> {
    let entry = repository.config.get("core.untrackedcache")?;
    match entry.value.as_deref() {
        None => Some(true),
        Some(value) => xgit_core::config::parse_bool(value),
    }
}

fn split_index_configured(repository: &Repository) -> Option<bool> {
    let entry = repository.config.get("core.splitindex")?;
    match entry.value.as_deref() {
        None => Some(true),
        Some(value) => xgit_core::config::parse_bool(value),
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum UntrackedCacheMode {
    #[default]
    Unspecified,
    Disable,
    Enable,
    Force,
    Test,
}

#[derive(Default)]
struct Last {
    reads_paths: bool,
    nul_terminated: bool,
    force_write: bool,
    refresh_is_quiet: bool,
    untracked_cache: UntrackedCacheMode,
    split_index: Option<bool>,
    fsmonitor: Option<bool>,
    /// -1 to show the version, 0 to keep it.
    version: i32,
}

struct Command<'a, 'out> {
    context: &'a mut Context<'out>,
    repository: &'a Repository,
    refs: &'a Refs,
    odb: &'a Odb,
    worktree: &'a Worktree<'a>,
    index: Index,
    /// The directory of the user below the worktree, empty or ending in a slash.
    prefix: Vec<u8>,
    in_work_tree: bool,
    add: AddOptions,
    remove: bool,
    info_only: bool,
    force_remove: bool,
    ignore_skip_worktree: bool,
    verbose: bool,
    mark_valid: Option<bool>,
    mark_skip_worktree: Option<bool>,
    executable: Option<bool>,
    has_errors: bool,
    exit_status: Option<u8>,
}

impl Command<'_, '_> {
    /// Acts on every word in order, then on what waits for the last one.
    fn follow(&mut self, steps: &mut Steps<'_, Id>) -> Result<Last> {
        let mut last = Last::default();
        let mut refresh = RefreshOptions::default();
        while let Some(step) = steps.step()? {
            match step {
                Step::Argument(word) => {
                    self.enter_work_tree()?;
                    self.update_argument(word.as_bytes())?;
                }
                Step::Option(event) => self.apply(&event, steps, &mut refresh, &mut last)?,
            }
        }

        if last.version < 0 {
            self.context.write(format!("{}\n", self.index.version()).as_bytes())?;
        } else if let version @ 1.. = last.version {
            let known = u32::try_from(version).ok().filter(|version| (2..=4).contains(version));
            let known = known.ok_or_else(|| Error::fatal(format!("index-version {version} not in range: 2..4")))?;
            self.report(&[format!("index-version: was {}, set to {known}", self.index.version()).as_bytes()])?;
            self.index.set_version(known);
        }
        if last.reads_paths {
            self.enter_work_tree()?;
            self.read_paths(last.nul_terminated)?;
        }
        match last.split_index {
            None => {}
            Some(true) => {
                if split_index_configured(self.repository) == Some(false) {
                    self.odb.notices().warning(
                        "core.splitIndex is set to false; remove or change it, if you really want to \
                         enable split index",
                    );
                }
                if self.index.is_split() {
                    self.index.mark_split_index_ordered();
                } else {
                    self.index.add_split_index();
                }
            }
            Some(false) => {
                if split_index_configured(self.repository) == Some(true) {
                    self.odb.notices().warning(
                        "core.splitIndex is set to true; remove or change it, if you really want to \
                         disable split index",
                    );
                }
                self.index.remove_split_index();
            }
        }
        match last.untracked_cache {
            UntrackedCacheMode::Unspecified => {}
            UntrackedCacheMode::Disable => {
                if untracked_cache_configured(self.repository) == Some(true) {
                    self.odb.notices().warning(
                        "core.untrackedCache is set to true; remove or change it, if you really want to \
                         disable the untracked cache",
                    );
                }
                self.index.remove_untracked_cache();
                self.report(&[b"Untracked cache disabled"])?;
            }
            UntrackedCacheMode::Test => {
                let supported = test_untracked_cache(self.repository)?;
                self.exit_status = Some(u8::from(!supported));
                return Ok(last);
            }
            UntrackedCacheMode::Enable | UntrackedCacheMode::Force => {
                if untracked_cache_configured(self.repository) == Some(false) {
                    self.odb.notices().warning(
                        "core.untrackedCache is set to false; remove or change it, if you really want to \
                         enable the untracked cache",
                    );
                }
                if self.index.extension(*b"UNTR").is_none() {
                    let work_tree = self.repository.work_tree.as_deref().ok_or_else(|| {
                        Error::fatal("this operation must be run in a work tree")
                    })?;
                    let shell = xgit_core::untracked_cache::new_shell_for(
                        self.repository,
                        xgit_core::untracked_cache::config_flags(self.repository)?,
                        self.odb.hash().raw_len(),
                    )?;
                    let encoded = shell.encode(self.odb.hash().raw_len());
                    self.index.set_extension(*b"UNTR", encoded);
                    self.report(&[
                        b"Untracked cache enabled for '",
                        work_tree.as_os_str().as_encoded_bytes(),
                        b"'",
                    ])?;
                }
            }
        }
        match last.fsmonitor {
            None => {}
            Some(true) => {
                let environment = self.context.environment.clone();
                let mode = xgit_core::fsmonitor::mode(self.repository, &environment)?;
                if let xgit_core::fsmonitor::Mode::Incompatible(reason) = &mode {
                    return Err(Error::fatal(xgit_core::fsmonitor::incompatible_message(self.repository, reason)));
                }
                if matches!(mode, xgit_core::fsmonitor::Mode::Disabled) {
                    self.odb.notices().warning(
                        "core.fsmonitor is unset; set it if you really want to enable fsmonitor",
                    );
                }
                xgit_core::fsmonitor::add_fsmonitor(&mut self.index, self.repository, &environment, self.odb)?;
                self.report(&[b"fsmonitor enabled"])?;
            }
            Some(false) => {
                let environment = self.context.environment.clone();
                let mode = xgit_core::fsmonitor::mode(self.repository, &environment)?;
                if matches!(mode, xgit_core::fsmonitor::Mode::Hook(_) | xgit_core::fsmonitor::Mode::Ipc) {
                    self.odb.notices().warning(
                        "core.fsmonitor is set; remove it if you really want to disable fsmonitor",
                    );
                }
                xgit_core::fsmonitor::remove_fsmonitor(&mut self.index);
                self.report(&[b"fsmonitor disabled"])?;
            }
        }
        Ok(last)
    }

    fn apply(
        &mut self,
        event: &Event<Id>,
        steps: &mut Steps<'_, Id>,
        refresh: &mut RefreshOptions,
        last: &mut Last,
    ) -> Result<()> {
        let on = !event.negated;
        match event.id {
            Id::Quiet => last.refresh_is_quiet = on,
            Id::IgnoreSubmodules => refresh.ignore_submodules = on,
            Id::Unmerged => refresh.unmerged = on,
            Id::IgnoreMissing => refresh.ignore_missing = on,
            Id::Refresh => self.refresh(*refresh, last.refresh_is_quiet)?,
            Id::ReallyRefresh => self.refresh(RefreshOptions { really: true, ..*refresh }, last.refresh_is_quiet)?,
            Id::Add => self.add.add = on,
            Id::Replace => self.add.replace = on,
            Id::Remove => self.remove = on,
            Id::InfoOnly => self.info_only = on,
            Id::ForceRemove => self.force_remove = on,
            Id::Verbose => self.verbose = on,
            Id::IgnoreSkipWorktreeEntries => self.ignore_skip_worktree = on,
            Id::AssumeUnchanged => self.mark_valid = Some(true),
            Id::NoAssumeUnchanged => self.mark_valid = Some(false),
            Id::SkipWorktree => self.mark_skip_worktree = Some(true),
            Id::NoSkipWorktree => self.mark_skip_worktree = Some(false),
            Id::Chmod => {
                self.executable = Some(match event.value.as_deref().map(|value| value.as_bytes()) {
                    Some(b"+x") => true,
                    Some(b"-x") => false,
                    _ => return Err(misuse("option 'chmod' expects \"+x\" or \"-x\"")),
                });
            }
            Id::Cacheinfo => self.add_cacheinfo(steps)?,
            Id::NullTerminated => last.nul_terminated = on,
            Id::Stdin => {
                must_be_last("stdin", steps)?;
                last.reads_paths = true;
            }
            Id::IndexInfo => {
                must_be_last("index-info", steps)?;
                self.add = AddOptions { add: true, replace: true };
                self.remove = true;
                self.read_index_info(last.nul_terminated)?;
            }
            Id::Unresolve => self.unresolve(steps.take(usize::MAX))?,
            Id::Again => self.update_again(steps.take(usize::MAX))?,
            Id::ClearResolveUndo => self.index.clear_resolve_undo(),
            Id::IndexVersion => last.version = options::small_integer("option `index-version'", event.value.as_deref())?,
            Id::ShowIndexVersion => last.version = if on { -1 } else { 0 },
            Id::ForceWriteIndex => last.force_write = on,
            Id::UntrackedCache => {
                last.untracked_cache = if on {
                    UntrackedCacheMode::Enable
                } else {
                    UntrackedCacheMode::Disable
                };
            }
            Id::ForceUntrackedCache => last.untracked_cache = UntrackedCacheMode::Force,
            Id::TestUntrackedCache => {
                last.untracked_cache = if on {
                    UntrackedCacheMode::Test
                } else {
                    UntrackedCacheMode::Unspecified
                };
            }
            Id::Fsmonitor => last.fsmonitor = Some(on),
            Id::SplitIndex => last.split_index = Some(on),
            // Without the negation, `refuse_missing_features` has ended the command; with it,
            // there is nothing to do because no fsmonitor-valid marks get this far.
            Id::FsmonitorValid | Id::NoFsmonitorValid => {}
        }
        Ok(())
    }

    fn enter_work_tree(&mut self) -> Result<()> {
        if !self.in_work_tree {
            self.context.enter_work_tree(self.repository)?;
            self.in_work_tree = true;
        }
        Ok(())
    }

    fn notices(&self) -> &Notices {
        self.odb.notices()
    }

    /// Prints a line for `--verbose`.
    fn report(&mut self, parts: &[&[u8]]) -> Result<()> {
        if self.verbose {
            self.context.write(&[&parts.concat()[..], b"\n"].concat())?;
        }
        Ok(())
    }

    /// Ends the command with a text of its own after the reason for a failure.
    fn or_die<T>(&self, result: Result<T>, parts: &[&[u8]]) -> Result<T> {
        match result {
            Err(Error::Failed { message, status: 1 }) => {
                self.notices().error(message);
                Err(Error::Fatal(parts.concat()))
            }
            other => other,
        }
    }

    fn pathspec_options(&self) -> ParseOptions<'_> {
        ParseOptions {
            prefix: (!self.prefix.is_empty()).then_some(&self.prefix),
            work_tree: self.repository.work_tree.as_deref(),
            git_dir: Some(&self.repository.git_dir),
            ..ParseOptions::default()
        }
    }

    fn update_argument(&mut self, argument: &[u8]) -> Result<()> {
        let path = path::prefix_path(self.repository, &self.prefix, argument)?;
        self.update_one(&path)?;
        if let Some(executable) = self.executable {
            self.expand_to_path(&path)?;
            let flip: &[u8] = if executable { b"+" } else { b"-" };
            if !self.index.set_executable(&path, executable) {
                return Err(Error::Fatal([b"git update-index: cannot chmod ", flip, b"x '", &path, b"'"].concat()));
            }
            self.report(&[b"chmod ", flip, b"x '", &path, b"'"])?;
        }
        flush(self.notices());
        Ok(())
    }

    fn expand_to_path(&mut self, path: &[u8]) -> Result<()> {
        let icase = self.repository.config.flag("core.ignorecase")?.unwrap_or(false);
        self.index.expand_to_path(
            self.repository,
            &self.context.environment,
            self.odb,
            path,
            icase,
        )
    }

    fn update_one(&mut self, path: &[u8]) -> Result<()> {
        self.expand_to_path(path)?;
        let needs_file = self.mark_valid.is_none() && self.mark_skip_worktree.is_none() && !self.force_remove;
        let file = needs_file.then(|| self.worktree.lstat(path));
        let mode = match &file {
            Some(Ok(meta)) => meta.permissions().mode(),
            _ => 0,
        };
        if !verify_path(path, mode, self.worktree.settings()) {
            self.notices().push(Notice::Plain([b"Ignoring path ", path].concat()));
            return Ok(());
        }
        let mark = match (self.mark_valid, self.mark_skip_worktree) {
            (Some(value), _) => Some((Flag::AssumeValid, value)),
            (None, Some(value)) => Some((Flag::SkipWorktree, value)),
            (None, None) => None,
        };
        if let Some((flag, value)) = mark {
            return match self.index.set_flag(path, flag, value) {
                true => Ok(()),
                false => Err(Error::Fatal([b"Unable to mark file ", path].concat())),
            };
        }
        let Some(file) = file else {
            self.index.remove(path)?;
            return self.report(&[b"remove '", path, b"'"]);
        };
        let result = self.process_path(path, file);
        self.or_die(result, &[b"Unable to process path ", path])?;
        self.report(&[b"add '", path, b"'"])
    }

    fn process_path(&mut self, path: &[u8], file: io::Result<Metadata>) -> Result<()> {
        if self.worktree.is_beyond_symlink(path) {
            return Err(Error::failed(message([&"'" as _, &path as _, &"' is beyond a symbolic link" as _])));
        }
        let old = self.index.find(path, Stage::Merged)?.cloned();
        if old.as_ref().is_some_and(|entry| entry.skip_worktree) {
            if self.remove && !self.ignore_skip_worktree {
                self.index.remove(path)?;
            }
            return Ok(());
        }
        match file {
            Ok(meta) if meta.is_dir() => self.process_directory(old.as_ref(), path, &meta),
            Ok(meta) => self.add_file(old.as_ref(), path, &meta),
            Err(error) if is_missing(&error) => self.remove_missing(path),
            Err(error) => {
                let reason = errno_text(&error);
                Err(Error::failed(message([&"lstat(\"" as _, &path as _, &"\"): " as _, &reason as _])))
            }
        }
    }

    fn remove_missing(&mut self, path: &[u8]) -> Result<()> {
        if !self.remove {
            return Err(about(path, ": does not exist and --remove not passed"));
        }
        self.index.remove(path)
    }

    /// A directory can only be the worktree of a submodule.
    fn process_directory(&mut self, old: Option<&Entry>, path: &[u8], meta: &Metadata) -> Result<()> {
        match old {
            Some(entry) if entry.mode != Mode::GITLINK => return self.remove_missing(path),
            None if self.index.has_below(path) => {
                return Err(about(path, ": is a directory - add individual files instead"));
            }
            _ => {}
        }
        match self.worktree.checked_out_commit(path)? {
            Some(_) => self.add_file(old, path, meta),
            None if old.is_some() => Ok(()),
            None => Err(about(path, ": is a directory - add files inside instead")),
        }
    }

    /// Upstream `add_one_path`.
    fn add_file(&mut self, old: Option<&Entry>, path: &[u8], meta: &Metadata) -> Result<()> {
        match old {
            Some(old) if self.worktree.matches(&self.index, old, meta, Trust::Marks)? => return Ok(()),
            Some(_) => {}
            None => self.index.check_paths_may_change()?,
        }
        let storage = if self.info_only { Storage::HashOnly } else { Storage::Write };
        let oid = self.worktree.hash_file(&self.index, path, meta, storage)?;
        let mode = self.worktree.mode(old, meta);
        self.add_entry(self.worktree.entry(path, mode, oid, meta))
    }

    fn add_entry(&mut self, entry: Entry) -> Result<()> {
        let path = entry.path.clone();
        match self.index.add(entry, self.add, self.worktree.settings()) {
            Ok(true) => return Ok(()),
            Ok(false) => {}
            Err(Error::Failed { message, .. }) => self.notices().error(message),
            Err(error) => return Err(error),
        }
        Err(about(&path, ": cannot add to the index - missing --add option?"))
    }

    /// Adds an object under a path without looking at a file. Upstream `add_cacheinfo`.
    fn add_object(&mut self, mode: u32, oid: Oid, path: &[u8], stage: Stage) -> Result<()> {
        if !verify_path(path, mode, self.worktree.settings()) {
            return Err(Error::failed(message([&"Invalid path '" as _, &path as _, &"'" as _])));
        }
        self.expand_to_path(path)?;
        let mut entry = Entry::new(path.to_vec(), stage, entry_mode(mode), oid);
        entry.assume_valid = self.worktree.settings().assume_unchanged;
        self.add_entry(entry)?;
        self.report(&[b"add '", path, b"'"])
    }

    fn add_cacheinfo(&mut self, steps: &mut Steps<'_, Id>) -> Result<()> {
        let hash = self.odb.hash();
        let joined = steps.rest().first().and_then(|word| joined_cacheinfo(word.as_bytes(), hash));
        let (mode, oid, path) = match joined {
            Some(entry) => {
                steps.take(1);
                entry
            }
            None => {
                let [mode, oid, path] = steps.take(3) else {
                    return Err(misuse("option 'cacheinfo' expects <mode>,<sha1>,<path>"));
                };
                let refuse = |word: &OsString| Error::Fatal([CANNOT_ADD, word.as_bytes()].concat());
                let bits = octal(mode.as_bytes()).filter(|(_, rest)| rest.is_empty()).ok_or_else(|| refuse(mode))?.0;
                let hex = oid.as_bytes().get(..hash.hex_len());
                let id = hex.and_then(|hex| Oid::from_hex(hash, hex)).ok_or_else(|| refuse(oid))?;
                (bits, id, path.as_bytes())
            }
        };
        let result = self.add_object(mode, oid, path, Stage::Merged);
        self.or_die(result, &[CANNOT_ADD, path])
    }

    fn read_index_info(&mut self, nul_terminated: bool) -> Result<()> {
        for_each_line(nul_terminated, |line| {
            let (mode, oid, stage, path) = index_info(line, self.odb.hash())
                .ok_or_else(|| Error::Fatal([b"malformed index info ", line].concat()))?;
            let path = unquote(path, nul_terminated, "git update-index: bad quoting of path name")?;
            if !verify_path(&path, mode, self.worktree.settings()) {
                self.notices().push(Notice::Plain([b"Ignoring path ", &path[..]].concat()));
                return Ok(());
            }
            if mode == 0 {
                self.expand_to_path(&path)?;
                return self.index.remove(&path);
            }
            let result = self.add_object(mode, oid, &path, stage);
            self.or_die(result, &[b"git update-index: unable to update ", &path])
        })
    }

    fn read_paths(&mut self, nul_terminated: bool) -> Result<()> {
        for_each_line(nul_terminated, |line| {
            let path = unquote(line, nul_terminated, "line is badly quoted")?;
            self.update_argument(&path)
        })
    }

    fn refresh(&mut self, options: RefreshOptions, quiet: bool) -> Result<()> {
        self.enter_work_tree()?;
        for stale in self.index.refresh(self.worktree, options)? {
            let text: &[u8] = match stale.reason {
                Reason::Unmerged => b": needs merge\n",
                _ if quiet => continue,
                _ => b": needs update\n",
            };
            self.context.write(&[&stale.path, text].concat())?;
            self.has_errors = true;
        }
        if self.index.has_racy_entries(self.worktree.settings()) {
            self.index.mark_changed();
        }
        Ok(())
    }

    fn unresolve(&mut self, words: &[OsString]) -> Result<()> {
        self.has_errors = false;
        for word in words {
            let path = path::prefix_path(self.repository, &self.prefix, word.as_bytes())?;
            match self.index.unmerge(&path, self.worktree.settings(), self.odb.notices()) {
                Ok(()) => {}
                Err(Error::Failed { message, .. }) => {
                    self.notices().error(message);
                    self.has_errors = true;
                }
                Err(error) => return Err(error),
            }
        }
        if self.has_errors {
            self.index.forget_changes();
        }
        Ok(())
    }

    /// Updates the merged paths whose entries differ from `HEAD`. Upstream `do_reupdate`.
    fn update_again(&mut self, words: &[OsString]) -> Result<()> {
        self.enter_work_tree()?;
        self.has_errors = false;
        let options = ParseOptions {
            flags: ParseFlags { prefer_cwd: true, ..ParseFlags::default() },
            globals: Global::from_environment(&self.context.environment)?,
            ..self.pathspec_options()
        };
        let words: Vec<&[u8]> = words.iter().map(|word| word.as_bytes()).collect();
        let pathspec = Pathspec::parse(&options, Magic::NONE, &words)?;
        let head = match self.refs.resolve(b"HEAD")? {
            Resolution::Found { oid, .. } => Some(oid),
            _ => None,
        };
        let mut at = 0;
        while let Some(entry) = self.index.entries().get(at) {
            at += 1;
            if entry.stage != Stage::Merged || !pathspec.matches(&entry.path, entry.mode == Mode::GITLINK) {
                continue;
            }
            if entry.mode.is_directory() {
                let unchanged = match &head {
                    Some(head) => {
                        let trimmed = entry.path.strip_suffix(b"/").unwrap_or(&entry.path);
                        tree::find(self.odb, head, trimmed)?
                            .is_some_and(|old| old.mode == Some(Mode::DIRECTORY) && old.oid == entry.oid)
                    }
                    None => false,
                };
                if !unchanged {
                    xgit_core::index::ensure_full_index(
                        &mut self.index,
                        self.repository,
                        &self.context.environment,
                        self.odb,
                    )?;
                    at = 0;
                    continue;
                }
            }
            if let Some(head) = &head
                && let Some(old) = tree::find(self.odb, head, &entry.path)?
                && old.mode == Some(entry.mode)
                && old.oid == entry.oid
            {
                continue;
            }
            let count = self.index.entries().len();
            let path = entry.path.clone();
            self.update_one(&path)?;
            if self.index.entries().len() != count {
                at = 0;
            }
        }
        Ok(())
    }
}

fn probe_say(text: &str) {
    let _ = io::stderr().lock().write_all(text.as_bytes());
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct ProbeStat {
    mtime: (i64, i64),
    ctime: (i64, i64),
    inode: u64,
    user: u32,
    group: u32,
    size: u64,
}

fn probe_stat(path: &std::path::Path) -> Result<ProbeStat> {
    let meta = fs::metadata(path).map_err(|error| Error::io("failed to stat", path, &error))?;
    Ok(ProbeStat {
        mtime: (meta.mtime(), meta.mtime_nsec()),
        ctime: (meta.ctime(), meta.ctime_nsec()),
        inode: meta.ino(),
        user: meta.uid(),
        group: meta.gid(),
        size: meta.size(),
    })
}

fn probe_sleep() {
    std::thread::sleep(std::time::Duration::from_secs(1));
}

/// Upstream `test_if_untracked_cache_is_supported`.
fn test_untracked_cache(repository: &Repository) -> Result<bool> {
    let work_tree = repository
        .work_tree
        .as_deref()
        .ok_or_else(|| Error::fatal("this operation must be run in a work tree"))?;
    let mut attempt = 0u32;
    let dir = loop {
        let name = if attempt == 0 {
            format!("mtime-test-{}", std::process::id())
        } else {
            format!("mtime-test-{}-{attempt}", std::process::id())
        };
        let candidate = work_tree.join(name);
        if fs::create_dir(&candidate).is_ok() {
            break candidate;
        }
        attempt += 1;
        if attempt > 100 {
            return Err(Error::fatal("Could not make temporary directory"));
        }
    };
    let cwd = repository.setup.directory.as_os_str().to_string_lossy();
    probe_say(&format!("Testing mtime in '{cwd}' "));
    let outcome = probe_untracked_cache(&dir);
    let _ = fs::remove_dir_all(&dir);
    outcome
}

fn probe_untracked_cache(dir: &std::path::Path) -> Result<bool> {
    let fail = |text: &str| -> Result<bool> {
        probe_say("\n");
        probe_say(&format!("{text}\n"));
        Ok(false)
    };
    let base = probe_stat(dir)?;
    probe_say(".");
    probe_sleep();
    let mut file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .open(dir.join("newfile"))
        .map_err(|error| Error::io("failed to create", &dir.join("newfile"), &error))?;
    let current = probe_stat(dir)?;
    if current == base {
        return fail("directory stat info does not change after adding a new file");
    }
    let base = current;
    probe_say(".");
    probe_sleep();
    fs::create_dir(dir.join("new-dir")).map_err(|error| Error::io("failed to create directory", &dir.join("new-dir"), &error))?;
    let current = probe_stat(dir)?;
    if current == base {
        return fail("directory stat info does not change after adding a new directory");
    }
    let base = current;
    probe_say(".");
    probe_sleep();
    file.write_all(b"data").map_err(|error| Error::io("failed to write", &dir.join("newfile"), &error))?;
    let current = probe_stat(dir)?;
    if current != base {
        return fail("directory stat info changes after updating a file");
    }
    probe_say(".");
    probe_sleep();
    fs::File::create(dir.join("new-dir/new"))
        .map_err(|error| Error::io("failed to create", &dir.join("new-dir/new"), &error))?;
    let current = probe_stat(dir)?;
    if current != base {
        return fail("directory stat info changes after adding a file inside subdirectory");
    }
    probe_say(".");
    probe_sleep();
    drop(file);
    fs::remove_file(dir.join("newfile"))
        .map_err(|error| Error::io("failed to delete file", &dir.join("newfile"), &error))?;
    let current = probe_stat(dir)?;
    if current == base {
        return fail("directory stat info does not change after deleting a file");
    }
    let base = current;
    probe_say(".");
    probe_sleep();
    fs::remove_file(dir.join("new-dir/new"))
        .map_err(|error| Error::io("failed to delete file", &dir.join("new-dir/new"), &error))?;
    fs::remove_dir(dir.join("new-dir"))
        .map_err(|error| Error::io("failed to delete directory", &dir.join("new-dir"), &error))?;
    let current = probe_stat(dir)?;
    if current == base {
        return fail("directory stat info does not change after deleting a directory");
    }
    probe_say("\n OK\n");
    Ok(true)
}

const CANNOT_ADD: &[u8] = b"git update-index: --cacheinfo cannot add ";

fn about(path: &[u8], text: &str) -> Error {
    Error::failed(message([&path as _, &text as _]))
}

/// A rejected option argument: one line and no usage text.
fn misuse(text: &str) -> Error {
    Error::Usage { text: format!("error: {text}\n").into_bytes(), requested: false }
}

fn must_be_last(name: &str, steps: &Steps<'_, Id>) -> Result<()> {
    match steps.rest() {
        [] => Ok(()),
        _ => Err(misuse(&format!("option '{name}' must be the last argument"))),
    }
}

fn flush(notices: &Notices) {
    let _ = notices.write_to(&mut io::stderr().lock());
}

/// An octal number after optional blanks and what follows it. `None` beyond 32 bits.
fn octal(text: &[u8]) -> Option<(u32, &[u8])> {
    let text = number::skip_blanks(text);
    let text = text.strip_prefix(b"+").unwrap_or(text);
    let end = text.iter().position(|byte| !matches!(byte, b'0'..=b'7')).unwrap_or(text.len());
    let number = std::str::from_utf8(&text[..end]).ok()?;
    Some((u32::from_str_radix(number, 8).ok()?, &text[end..]))
}

/// `<mode>,<object>,<path>`.
fn joined_cacheinfo(word: &[u8], hash: HashKind) -> Option<(u32, Oid, &[u8])> {
    let (mode, rest) = octal(word)?;
    let (hex, rest) = rest.strip_prefix(b",")?.split_at_checked(hash.hex_len())?;
    Some((mode, Oid::from_hex(hash, hex)?, rest.strip_prefix(b",")?))
}

/// `<mode> <object>`, `<mode> <type> <object>` or `<mode> <object> <stage>`, then a tab and the
/// path.
fn index_info(line: &[u8], hash: HashKind) -> Option<(u32, Oid, Stage, &[u8])> {
    let (mode, rest) = octal(line)?;
    let tab = rest.iter().position(|&byte| byte == b'\t')?;
    let (fields, path) = (&rest[..tab], &rest[tab + 1..]);
    let (fields, stage) = match fields {
        [_, .., b' ', b'0'] => (&fields[..tab - 2], Stage::Merged),
        [_, .., b' ', b'1'] => (&fields[..tab - 2], Stage::Base),
        [_, .., b' ', b'2'] => (&fields[..tab - 2], Stage::Ours),
        [_, .., b' ', b'3'] => (&fields[..tab - 2], Stage::Theirs),
        _ => (fields, Stage::Merged),
    };
    let (before, hex) = fields.split_at_checked(fields.len().checked_sub(hash.hex_len())?)?;
    let is_separated = before.starts_with(b" ") && before.ends_with(b" ");
    Some((mode, Oid::from_hex(hash, hex).filter(|_| is_separated)?, stage, path))
}

/// Undoes the quoting that listing commands apply to unusual paths.
fn unquote(path: &[u8], nul_terminated: bool, failure: &str) -> Result<Vec<u8>> {
    if nul_terminated || !path.starts_with(b"\"") {
        return Ok(path.to_vec());
    }
    let (path, _) = quote::unquote_c_style(path).ok_or_else(|| Error::fatal(failure))?;
    Ok(path)
}

/// Reads standard input. A NUL ends the text of a line, as in upstream's strings.
fn for_each_line(nul_terminated: bool, mut act: impl FnMut(&[u8]) -> Result<()>) -> Result<()> {
    let delimiter = if nul_terminated { b'\0' } else { b'\n' };
    let mut input = io::stdin().lock();
    let mut line = Vec::new();
    loop {
        line.clear();
        let count = input
            .read_until(delimiter, &mut line)
            .map_err(|error| Error::fatal(format!("read error from stdin: {}", errno_text(&error))))?;
        if count == 0 {
            return Ok(());
        }
        line.pop_if(|last| *last == delimiter);
        let end = line.iter().position(|&byte| byte == 0).unwrap_or(line.len());
        act(&line[..end])?;
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;

    use xgit_core::environment::Environment;

    use super::*;

    const EMPTY_BLOB: &str = "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391";

    fn repository(name: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("xgit-update-index-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join(".git/objects")).unwrap();
        fs::create_dir_all(root.join(".git/refs")).unwrap();
        fs::write(root.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        root
    }

    fn update(root: &std::path::Path, words: &[&str]) -> (Result<u8>, String) {
        let mut environment = Environment::default();
        environment.set("GIT_DIR", root.join(".git"));
        environment.set("GIT_WORK_TREE", root);
        environment.set("GIT_CONFIG_NOSYSTEM", "1");
        environment.set("GIT_CONFIG_GLOBAL", "/dev/null");
        let words: Vec<OsString> = words.iter().map(OsString::from).collect();
        let mut out = Vec::new();
        let result = run(&mut Context::new(environment, &mut out), &words);
        (result, String::from_utf8(out).unwrap())
    }

    #[test]
    fn a_held_lock_ends_only_a_command_that_has_something_to_write() {
        let root = repository("lock");
        let entry = format!("100644,{EMPTY_BLOB},a");
        assert_eq!(update(&root, &["--add", "--cacheinfo", &entry]).0, Ok(0));
        let index = root.join(".git/index");
        let lock = root.join(".git/index.lock");
        let before = fs::read(&index).unwrap();
        fs::write(&lock, "held").unwrap();

        assert_eq!(update(&root, &["--show-index-version"]), (Ok(0), "2\n".to_owned()));
        let (result, _) = update(&root, &["--chmod=+x", "--force-remove", "--force-write-index"]);
        assert!(matches!(&result, Err(Error::Fatal(text)) if text.starts_with(b"Unable to create '")), "{result:?}");
        assert_eq!(update(&root, &["-q", "--force-write-index"]).0, Err(Error::Status(128)));
        assert_eq!((fs::read(&index).unwrap(), fs::read(&lock).unwrap()), (before, b"held".to_vec()));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn missing_features_are_refused_before_earlier_words_act() {
        let root = repository("refused");
        let entry = format!("100644,{EMPTY_BLOB},a");
        for option in ["--fsmonitor-valid"] {
            let (result, _) = update(&root, &["--add", "--cacheinfo", &entry, option]);
            assert!(matches!(result, Err(Error::Unsupported(_))), "{option}: {result:?}");
            assert!(!root.join(".git/index").exists());
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn index_info_lines_have_three_forms() {
        let hash = HashKind::Sha1;
        let oid = Oid::from_hex(hash, EMPTY_BLOB.as_bytes()).unwrap();
        let read = |line: &str| index_info(line.as_bytes(), hash).map(|(mode, id, stage, path)| (mode, id, stage, path.to_vec()));
        let expected = |stage| Some((0o100_644, oid, stage, b"a b".to_vec()));
        assert_eq!(read(&format!("100644 {EMPTY_BLOB}\ta b")), expected(Stage::Merged));
        assert_eq!(read(&format!("100644 blob {EMPTY_BLOB}\ta b")), expected(Stage::Merged));
        assert_eq!(read(&format!("100644 {EMPTY_BLOB} 2\ta b")), expected(Stage::Ours));
        for bad in ["", "100644", "100644 1\ta", "8 1\ta", &format!("100644{EMPTY_BLOB}\ta"), &format!("100644 {EMPTY_BLOB} 4\ta")] {
            assert_eq!(read(bad), None, "{bad}");
        }
    }
}
