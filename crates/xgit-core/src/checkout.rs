//! Switching branches and restoring paths: `git checkout`.
//!
//! Ported from upstream `builtin/checkout.c` and `checkout.c`, with the shared concepts
//! from `unpack_trees`, `entry`, `index`, `pathspec`, `branch`, `object_name`, `refs`,
//! `hooks`, `xmerge` and `advice`.

mod patch;
mod paths;
mod submodule;
mod switch;
mod tracking;

use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;

use crate::advice::{Advice, Topic};
use crate::branch::Track;
use crate::config::Config;
use crate::environment::Environment;
use crate::error::{errno_text, message};
use crate::hooks::{self, Hooks, Place, RunOptions};
use crate::index::{Index, WritePolicy};
use crate::lockfile::Lock;
use crate::object_name::{Answer, Hint, ObjectNames, Options as NameOptions};
use crate::odb::Odb;
use crate::oid::Oid;
use crate::pathspec::{Global, Magic, ParseFlags, ParseOptions, Pathspec};
use crate::refs::Refs;
use crate::reffilter::Workspace;
use crate::repository::{Discovery, Repository};
use crate::{Error, Result};

pub use paths::checkout_paths;
#[doc(hidden)]
pub use switch::checkout_branch;

/// Upstream `struct checkout_opts`, with the defaults `cmd_checkout` sets.
#[derive(Clone, Debug)]
pub struct Options {
    pub patch_mode: bool,
    pub patch_context: i32,
    pub patch_interhunk_context: i32,
    pub auto_advance: bool,
    pub quiet: bool,
    /// `-1` when unspecified, `0` off, `1` on.
    pub merge: i32,
    pub force: bool,
    pub force_detach: bool,
    pub implicit_detach: bool,
    pub writeout_stage: u8,
    pub overwrite_ignore: bool,
    pub ignore_skipworktree: bool,
    pub ignore_other_worktrees: bool,
    /// `-1` for automatic, `0` off, `1` on.
    pub show_progress: i32,
    pub count_checkout_paths: bool,
    /// `-1` when unspecified, `0` for `--no-overlay`, `1` for `--overlay`.
    pub overlay_mode: i32,
    pub dwim_new_local_branch: bool,
    /// Whether `--guess` or `--no-guess` was given on the command line.
    pub guess_given: bool,
    pub discard_changes: bool,
    pub accept_ref: bool,
    pub accept_pathspec: bool,
    pub switch_branch_doing_nothing_is_ok: bool,
    pub only_merge_on_switching_branches: bool,
    pub can_switch_when_in_progress: bool,
    pub orphan_from_empty_tree: bool,
    pub empty_pathspec_ok: bool,
    /// `-2` means the command default, `-1` default off, `0` off, `1` on.
    pub checkout_index: i32,
    pub checkout_worktree: i32,
    pub ignore_unmerged_opt: &'static str,
    pub ignore_unmerged: bool,
    pub pathspec_file_nul: bool,
    pub pathspec_from_file: Option<Vec<u8>>,
    pub new_branch: Option<Vec<u8>>,
    pub new_branch_force: Option<Vec<u8>>,
    pub new_orphan_branch: Option<Vec<u8>>,
    pub new_branch_log: bool,
    /// `None` is upstream `BRANCH_TRACK_UNSPECIFIED`.
    pub track: Option<Track>,
    /// `-1` when unspecified, else the conflict style name index: merge 0, diff3 1, zdiff3 2.
    pub conflict_style: i32,
    pub from_treeish: Option<Vec<u8>>,
    pub branch_exists: bool,
    /// `--recurse-submodules` value: `None` unless the option appeared; `Some(None)` for the
    /// bare option.
    pub recurse_submodules: Option<Option<Vec<u8>>>,

    pub source_tree: Option<Oid>,
    pub pathspec: Pathspec,
    pub conflict_style_name: Option<crate::xmerge::ConflictStyle>,
}

impl Options {
    /// The defaults of `cmd_checkout`.
    pub fn checkout() -> Self {
        Self {
            patch_mode: false,
            patch_context: -1,
            patch_interhunk_context: -1,
            auto_advance: true,
            quiet: false,
            merge: -1,
            force: false,
            force_detach: false,
            implicit_detach: true,
            writeout_stage: 0,
            overwrite_ignore: true,
            ignore_skipworktree: false,
            ignore_other_worktrees: false,
            show_progress: -1,
            count_checkout_paths: false,
            overlay_mode: -1,
            dwim_new_local_branch: true,
            guess_given: false,
            discard_changes: false,
            accept_ref: true,
            accept_pathspec: true,
            switch_branch_doing_nothing_is_ok: true,
            only_merge_on_switching_branches: false,
            can_switch_when_in_progress: true,
            orphan_from_empty_tree: false,
            empty_pathspec_ok: true,
            checkout_index: -2,
            checkout_worktree: -2,
            ignore_unmerged_opt: "",
            ignore_unmerged: false,
            pathspec_file_nul: false,
            pathspec_from_file: None,
            new_branch: None,
            new_branch_force: None,
            new_orphan_branch: None,
            new_branch_log: false,
            track: None,
            conflict_style: -1,
            from_treeish: None,
            branch_exists: false,
            recurse_submodules: None,
            source_tree: None,
            pathspec: Pathspec::default(),
            conflict_style_name: None,
        }
    }

    pub fn merge_enabled(&self) -> bool {
        self.merge == 1
    }

    pub fn overlay(&self) -> bool {
        self.overlay_mode != 0
    }
}

/// What one invocation of checkout carries besides its options.
pub struct Session<'a, 'w> {
    pub workspace: &'a Workspace<'a>,
    pub repository: &'a Repository,
    pub environment: &'a Environment,
    pub refs: &'a Refs,
    pub odb: &'a Odb,
    pub index_path: &'a Path,
    /// The directory the command started in, before moving to the worktree root.
    pub original_directory: &'a Path,
    /// The current directory from the worktree root, with a trailing slash unless empty.
    pub prefix: Vec<u8>,
    pub out: &'w mut dyn std::io::Write,
    pub err: &'w mut dyn std::io::Write,
}

impl Session<'_, '_> {
    pub fn names(&self) -> ObjectNames<'_> {
        self.workspace.names()
    }

    /// Writes everything recorded so far, keeping the order of notices and direct output.
    pub fn flush_messages(&mut self) {
        let _ = self.workspace.write_messages(self.err);
    }

    pub fn write_err(&mut self, bytes: &[u8]) {
        self.flush_messages();
        let _ = self.err.write_all(bytes);
    }

    pub fn write_out(&mut self, bytes: &[u8]) {
        self.flush_messages();
        let _ = self.out.write_all(bytes);
    }

    pub fn error_line(&mut self, text: &[u8]) {
        let mut line = b"error: ".to_vec();
        line.extend_from_slice(text);
        line.push(b'\n');
        self.write_err(&line);
    }

    pub fn warning_line(&mut self, text: &[u8]) {
        let mut line = b"warning: ".to_vec();
        line.extend_from_slice(text);
        line.push(b'\n');
        self.write_err(&line);
    }

    pub fn advice(&mut self, topic: Topic, text: &[u8]) {
        let Ok(advice) = Advice::load(self.environment, &self.repository.config) else { return };
        if !advice.is_enabled(topic) {
            return;
        }
        let notices = crate::odb::Notices::default();
        advice.give(topic, text, &notices);
        let mut out = Vec::new();
        if notices.write_to(&mut out).is_err() {
            return;
        }
        self.flush_messages();
        let _ = self.err.write_all(&out);
    }

    /// `repo_get_oid_mb`: a name, or `A...B` whose unique merge base it names.
    pub fn resolve_mb(&self, name: &[u8]) -> Result<Option<Oid>> {
        if let Some(dots) = name.windows(3).position(|window| window == b"...") {
            let left: &[u8] = &name[..dots];
            let right: &[u8] = &name[dots + 3..];
            let resolve = |text: &[u8], me: &Self| -> Result<Option<Oid>> {
                if text.is_empty() {
                    return me.resolve_committish(b"HEAD");
                }
                me.resolve_committish(text)
            };
            let (Some(left), Some(right)) = (resolve(left, self)?, resolve(right, self)?) else {
                return Ok(None);
            };
            let mut walk = crate::revwalk::Walk::new(self.odb, self.repository, self.environment, self.workspace.directory);
            let mut bases = walk.merge_bases(left, right)?;
            if bases.len() != 1 {
                return Ok(None);
            }
            return Ok(bases.pop());
        }
        self.resolve_oid(name)
    }

    pub fn resolve_oid(&self, name: &[u8]) -> Result<Option<Oid>> {
        let names = self.names();
        match names.resolve(name, &NameOptions { hint: Hint::Any, ..NameOptions::default() })? {
            Answer::Found(found) => Ok(Some(found.oid)),
            _ => Ok(None),
        }
    }

    pub fn resolve_committish(&self, name: &[u8]) -> Result<Option<Oid>> {
        let Some(oid) = self.resolve_oid(name)? else { return Ok(None) };
        let names = self.names();
        names.peel_to_commit(&oid)
    }

    /// Upstream `lookup_commit_reference_gently`.
    pub fn peel_commit(&self, oid: &Oid, quiet: bool) -> Result<Option<Oid>> {
        let names = self.names();
        let _ = quiet;
        names.peel_to_commit(oid)
    }

    /// The tree of a commit, or the tree an object leads to.
    pub fn tree_of_commit(&self, oid: &Oid) -> Result<Option<Oid>> {
        let Ok(Some(commit)) = self.odb.commit(oid) else { return Ok(None) };
        Ok(Some(commit.tree))
    }
}

/// A copy of the repository whose configuration reports `submodule.recurse=false`.
///
/// The shared checkout entry writer refuses gitlinks while that setting is on, since
/// commands without submodule support cannot update them. This module does update them,
/// so it unpacks with this view while the caller's own decision keeps the real value.
pub(crate) fn without_submodule_recurse(
    repository: &Repository,
    environment: &Environment,
    directory: &Path,
) -> Result<Option<Repository>> {
    if !repository.config.flag("submodule.recurse")?.unwrap_or(false) {
        return Ok(None);
    }
    let mut shadow_environment = environment.clone();
    shadow_environment.push_config(b"submodule.recurse", Some(b"false"));
    match Repository::discover(&shadow_environment, directory)? {
        Discovery::Found(found) => Ok(Some(found)),
        Discovery::NotFound(_) => Ok(None),
    }
}

/// Runs `git checkout`. `arguments` are the words left after option parsing, including `--`.
pub fn run(
    workspace: &Workspace<'_>,
    index_path: &Path,
    original_directory: &Path,
    prefix: &[u8],
    mut options: Options,
    arguments: &[OsString],
    out: &mut dyn std::io::Write,
    err: &mut dyn std::io::Write,
) -> Result<u8> {
    let repository = workspace.repository;
    let advice = Advice::load(workspace.environment, &repository.config)?;
    let _ = advice;
    if !options.guess_given
        && let Some(value) = repository.config.flag("checkout.guess")?
    {
        options.dwim_new_local_branch = value;
    }
    let mut session = Session {
        workspace,
        repository,
        environment: workspace.environment,
        refs: workspace.refs(),
        odb: workspace.odb(),
        index_path,
        original_directory,
        prefix: prefix.to_vec(),
        out,
        err,
    };
    let result = checkout_main(&mut session, &mut options, arguments);
    session.flush_messages();
    result
}

fn checkout_main(session: &mut Session<'_, '_>, options: &mut Options, arguments: &[OsString]) -> Result<u8> {
    if options.patch_context < -1 {
        return Err(Error::fatal("'--unified' cannot be negative"));
    }
    if options.patch_interhunk_context < -1 {
        return Err(Error::fatal("'--inter-hunk-context' cannot be negative"));
    }
    if !options.patch_mode {
        if options.patch_context != -1 {
            return Err(Error::fatal("the option '--unified' requires '--patch'"));
        }
        if options.patch_interhunk_context != -1 {
            return Err(Error::fatal("the option '--inter-hunk-context' requires '--patch'"));
        }
        if !options.auto_advance {
            return Err(Error::fatal("the option '--no-auto-advance' requires '--patch'"));
        }
    }
    if options.show_progress < 0 {
        options.show_progress = if options.quiet || !std::io::IsTerminal::is_terminal(&std::io::stderr()) { 0 } else { 1 };
    }
    if options.merge == -1 {
        options.merge = i32::from(options.conflict_style >= 0);
    }
    if options.force {
        options.discard_changes = true;
        options.ignore_unmerged_opt = "--force";
        options.ignore_unmerged = true;
    }
    let branch_options = usize::from(options.new_branch.is_some())
        + usize::from(options.new_branch_force.is_some())
        + usize::from(options.new_orphan_branch.is_some());
    if branch_options > 1 {
        return Err(Error::fatal("options '-b', '-B', and '--orphan' cannot be used together"));
    }
    if options.overlay_mode == 1 && options.patch_mode {
        return Err(Error::fatal("options '-p' and '--overlay' cannot be used together"));
    }
    if options.checkout_index >= 0 || options.checkout_worktree >= 0 {
        if options.checkout_index < 0 {
            options.checkout_index = 0;
        }
        if options.checkout_worktree < 0 {
            options.checkout_worktree = 0;
        }
    } else {
        if options.checkout_index < 0 {
            options.checkout_index = -options.checkout_index - 1;
        }
        if options.checkout_worktree < 0 {
            options.checkout_worktree = -options.checkout_worktree - 1;
        }
    }
    if options.from_treeish.is_none() && options.checkout_index != 0 {
        options.from_treeish = Some(b"HEAD".to_vec());
    }
    if options.new_branch_force.is_some() {
        options.new_branch = options.new_branch_force.clone();
    }
    if options.new_orphan_branch.is_some() {
        options.new_branch = options.new_orphan_branch.clone();
    }
    let mut args: Vec<Vec<u8>> = arguments.iter().map(|arg| arg.as_bytes().to_vec()).collect();
    if options.track.is_some() && options.new_branch.is_none() {
        let Some(argv0) = args.first() else {
            return Err(Error::fatal("--track needs a branch name"));
        };
        if argv0 == b"--" {
            return Err(Error::fatal("--track needs a branch name"));
        }
        let mut rest: &[u8] = argv0;
        if let Some(tail) = rest.strip_prefix(b"refs/") {
            rest = tail;
        }
        if let Some(tail) = rest.strip_prefix(b"remotes/") {
            rest = tail;
        }
        let Some(slash) = rest.iter().position(|&byte| byte == b'/') else {
            return Err(Error::fatal("missing branch name; try -b"));
        };
        if slash + 1 >= rest.len() {
            return Err(Error::fatal("missing branch name; try -b"));
        }
        options.new_branch = Some(rest[slash + 1..].to_vec());
    }
    let mut new_branch_info = switch::BranchInfo::default();
    let mut consumed = 0usize;
    if !args.is_empty() && options.accept_ref {
        let dwim_ok = !options.patch_mode
            && options.dwim_new_local_branch
            && options.track.is_none()
            && options.new_branch.is_none();
        consumed = switch::parse_branchname_arg(session, options, &args, dwim_ok, &mut new_branch_info)?;
    } else if !options.accept_ref && options.from_treeish.is_some() {
        let from = options.from_treeish.clone().unwrap_or_default();
        let Some(rev) = session.resolve_mb(&from)? else {
            return Err(Error::fatal(message([&"could not resolve '" as _, &from as _, &"'" as _])));
        };
        switch::setup_new_branch_info_and_source_tree(session, options, &mut new_branch_info, &rev, &from)?;
        if options.source_tree.is_none() {
            return Err(Error::fatal(message([&"reference is not a tree: " as _, &from as _])));
        }
    }
    args.drain(..consumed);

    if !args.is_empty() {
        let globals = Global::from_environment(session.environment)?;
        let prefix = if session.prefix.is_empty() { None } else { Some(session.prefix.as_slice()) };
        let parse_options = ParseOptions {
            flags: ParseFlags::default(),
            globals,
            prefix,
            work_tree: session.repository.work_tree.as_deref(),
            git_dir: Some(session.repository.git_dir.as_path()),
        };
        let refs: Vec<&[u8]> = args.iter().map(Vec::as_slice).collect();
        options.pathspec = Pathspec::parse(&parse_options, Magic::NONE, &refs)?;
        if options.pathspec.items.is_empty() {
            return Err(Error::fatal("invalid path specification"));
        }
        if options.new_branch.is_some() && args.len() == 1 && new_branch_info.commit.is_none() {
            let name = options.new_branch.as_deref().unwrap_or_default();
            return Err(Error::fatal(message([
                &"'" as _,
                &args[0] as _,
                &"' is not a commit and a branch '" as _,
                &name as _,
                &"' cannot be created from it" as _,
            ])));
        }
        if options.force_detach {
            return Err(Error::fatal(message([
                &"git checkout: --detach does not take a path argument '" as _,
                &args[0] as _,
                &"'" as _,
            ])));
        }
    }
    if let Some(file) = options.pathspec_from_file.clone() {
        if !options.pathspec.items.is_empty() {
            return Err(Error::fatal("'--pathspec-from-file' and pathspec arguments cannot be used together"));
        }
        if options.force_detach {
            return Err(Error::fatal("options '--pathspec-from-file' and '--detach' cannot be used together"));
        }
        if options.patch_mode {
            return Err(Error::fatal("options '--pathspec-from-file' and '--patch' cannot be used together"));
        }
        options.pathspec = parse_pathspec_file(session, &file, options.pathspec_file_nul)?;
    } else if options.pathspec_file_nul {
        return Err(Error::fatal("the option '--pathspec-file-nul' requires '--pathspec-from-file'"));
    }
    options.pathspec.recursive = true;
    if !options.pathspec.items.is_empty() {
        let count = i32::from(options.writeout_stage != 0)
            + i32::from(options.force)
            + i32::from(options.merge_enabled());
        if count > 1 {
            return Err(Error::fatal(
                "git checkout: --ours/--theirs, --force and --merge are incompatible when\nchecking out of the index.",
            ));
        }
    } else if options.accept_pathspec && !options.empty_pathspec_ok && !options.patch_mode {
        return Err(Error::fatal("you must specify path(s) to restore"));
    }
    if let Some(name) = options.new_branch.clone() {
        if options.new_branch_force.is_some() {
            options.branch_exists = switch::validate_branchname(session, &name)?;
        } else {
            options.branch_exists = switch::validate_new_branchname(session, &name, false)?;
        }
    }
    if options.patch_mode || !options.pathspec.items.is_empty() {
        paths::checkout_paths(session, options, &new_branch_info)
    } else {
        switch::checkout_branch(session, options, new_branch_info)
    }
}

fn parse_pathspec_file(session: &mut Session<'_, '_>, file: &[u8], nul: bool) -> Result<Pathspec> {
    let data = if file == b"-" {
        let mut data = Vec::new();
        std::io::Read::read_to_end(&mut std::io::stdin().lock(), &mut data)
            .map_err(|error| Error::fatal(format!("unable to read from standard input: {}", errno_text(&error))))?;
        data
    } else {
        std::fs::read(OsStr::from_bytes(file))
            .map_err(|error| Error::io("could not open", Path::new(OsStr::from_bytes(file)), &error))?
    };
    let mut parsed: Vec<Vec<u8>> = Vec::new();
    let delimiter = if nul { 0 } else { b'\n' };
    let mut rest = data.as_slice();
    while !rest.is_empty() {
        let end = rest.iter().position(|&byte| byte == delimiter).unwrap_or(rest.len());
        let mut line = rest[..end].to_vec();
        rest = if end < rest.len() { &rest[end + 1..] } else { &[] };
        if !nul && line.last() == Some(&b'\r') {
            line.pop();
        }
        if !nul && line.first() == Some(&b'"') {
            let Some((unquoted, _)) = crate::quote::unquote_c_style(&line) else {
                return Err(Error::fatal(message([
                    &"line is badly quoted: " as _,
                    &line as _,
                ])));
            };
            line = unquoted;
        }
        parsed.push(line);
    }
    let globals = Global::from_environment(session.environment)?;
    let prefix = if session.prefix.is_empty() { None } else { Some(session.prefix.as_slice()) };
    let parse_options = ParseOptions {
        flags: ParseFlags::default(),
        globals,
        prefix,
        work_tree: session.repository.work_tree.as_deref(),
        git_dir: Some(session.repository.git_dir.as_path()),
    };
    let refs: Vec<&[u8]> = parsed.iter().map(Vec::as_slice).collect();
    Pathspec::parse(&parse_options, Magic::NONE, &refs)
}

/// Upstream `post_checkout_hook`.
pub fn post_checkout_hook(session: &mut Session<'_, '_>, old: Option<Oid>, new: Option<Oid>, changed: bool) -> Result<i32> {
    let zero = Oid::null(session.odb.hash());
    let arguments = vec![
        OsString::from(old.as_ref().unwrap_or(&zero).to_string()),
        OsString::from(new.as_ref().unwrap_or(&zero).to_string()),
        OsString::from(if changed { "1" } else { "0" }),
    ];
    let place = Place {
        repository: Some(session.repository),
        directory: &session.repository.setup.directory,
        prefix: std::ffi::OsString::new(),
    };
    let advises = hooks::advises(&session.repository.config)?;
    let hooks = Hooks::load(
        place,
        &session.repository.config,
        session.environment,
        advises,
        session.odb.notices(),
    )?;
    let options = RunOptions { arguments: &arguments, stdin: None, jobs: None, is_required: false };
    hooks.run(OsStr::new("post-checkout"), &options)
}

pub fn config_string(config: &Config, key: &str) -> Result<Option<Vec<u8>>> {
    Ok(config.string(key)?.map(<[u8]>::to_vec))
}

fn parse_merge_labels(data: &[u8]) -> Option<[Vec<u8>; 3]> {
    let mut labels = [Vec::new(), Vec::new(), Vec::new()];
    let mut rest = data;
    for slot in &mut labels {
        let end = rest.iter().position(|&byte| byte == b'\n');
        let line = match end {
            Some(end) => &rest[..end],
            None if rest.is_empty() => return None,
            None => rest,
        };
        *slot = line.strip_suffix(b"\r").unwrap_or(line).to_vec();
        rest = match end {
            Some(end) => &rest[end + 1..],
            None => &[],
        };
    }
    Some(labels)
}

/// Upstream `read_merge_labels`; the default labels when the file is missing or short.
pub(super) fn merge_labels(repository: &Repository) -> [Vec<u8>; 3] {
    const DEFAULT: [&[u8]; 3] = [b"base", b"ours", b"theirs"];
    std::fs::read(repository.git_dir.join("MERGE_LABELS"))
        .ok()
        .and_then(|data| parse_merge_labels(&data))
        .unwrap_or_else(|| DEFAULT.map(<[u8]>::to_vec))
}

/// Upstream `write_merge_labels`.
pub(super) fn write_merge_labels(repository: &Repository, labels: &[Vec<u8>; 3]) -> Result<()> {
    use std::io::Write as _;
    let path = repository.git_dir.join("MERGE_LABELS");
    let mut lock = crate::lockfile::Lock::acquire(&path, crate::lockfile::LockOptions::default())?;
    for label in labels {
        lock.write_all(label).map_err(|error| Error::io("could not write", &path, &error))?;
        lock.write_all(b"\n").map_err(|error| Error::io("could not write", &path, &error))?;
    }
    lock.commit().map_err(|error| Error::io("could not write", &path, &error))
}

/// Stash creation and application for `autostash`, ported from upstream `sequencer.c`,
/// `builtin/stash.c` and `reset.c`.
pub(super) mod autostash {
    use std::collections::BTreeMap;
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt as _;
    use std::path::Path;

    use crate::cache_tree::{self, Answer as TreeAnswer, WriteFlags};
    use crate::commit_object::Commit;
    use crate::error::message;
    use crate::ident::{self, IdentFlags, IdentSettings};
    use crate::index::{
        AddOptions, Entry, Index, RefreshOptions, Settings, Stage, Storage, Trust, Worktree, WritePolicy,
    };
    use crate::lockfile::Lock;
    use crate::loose;
    use crate::merge_ort::{self, Options as MergeOptions};
    use crate::object::ObjectKind;
    use crate::odb::Odb;
    use crate::oid::Oid;
    use crate::pathspec::Pathspec;
    use crate::refs::{LogPolicy, NewValue, RefUpdate, Resolution, SymbolicPolicy, Target, UpdateContext};
    use crate::tree::{self, Mode, Visit};
    use crate::unpack_trees::{Merge, Reset, UnpackOptions, unpack_trees};
    use crate::xmerge::{MergeParams};
    use crate::{Error, Result};

    use super::{Options, Session};

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum ApplyResult {
        Clean,
        Conflict,
        Error,
    }

    pub struct Labels<'a> {
        pub base: Option<&'a [u8]>,
        pub ours: Option<&'a [u8]>,
        pub theirs: Option<&'a [u8]>,
    }

    fn write_flags() -> WriteFlags {
        WriteFlags { missing_ok: true, ignore_cache_tree: true, silent: true, ..WriteFlags::default() }
    }

    fn index_tree(index: &mut Index, odb: &Odb, writer: &loose::Writer<'_>) -> Result<Option<Oid>> {
        match cache_tree::write_tree(index, odb, writer, write_flags(), None)? {
            TreeAnswer::Tree(oid) => Ok(Some(oid)),
            _ => Ok(None),
        }
    }

    fn tree_entries(odb: &Odb, tree_oid: Oid) -> Result<Vec<(Vec<u8>, Mode, Oid)>> {
        let mut entries = Vec::new();
        let mut visit = |entry: &tree::Entry<'_>, _base: &[u8], path: &[u8]| -> Result<Visit> {
            if entry.mode.is_directory() {
                return Ok(Visit::Recurse);
            }
            entries.push((path.to_vec(), entry.mode, entry.oid));
            Ok(Visit::Skip)
        };
        tree::read_tree(odb, &tree_oid, &Pathspec::default(), i64::MAX, &mut visit)?;
        Ok(entries)
    }

    fn tree_entry_map(odb: &Odb, tree_oid: Option<Oid>) -> Result<BTreeMap<Vec<u8>, (Mode, Oid)>> {
        let mut map = BTreeMap::new();
        if let Some(tree_oid) = tree_oid {
            for (path, mode, oid) in tree_entries(odb, tree_oid)? {
                map.insert(path, (mode, oid));
            }
        }
        Ok(map)
    }

    fn write_commit(
        session: &Session<'_, '_>,
        writer: &loose::Writer<'_>,
        tree_oid: Oid,
        parents: &[Oid],
        message_bytes: &[u8],
    ) -> Result<Oid> {
        let settings = IdentSettings::from_config(&session.repository.config)?;
        let author = ident::author_info(session.environment, &settings, IdentFlags::STRICT)
            .map_err(ident::report_failure)?;
        let committer = ident::committer_info(session.environment, &settings, IdentFlags::STRICT)
            .map_err(ident::report_failure)?;
        let commit = Commit {
            tree: tree_oid,
            parents: parents.to_vec(),
            author,
            committer,
            encoding: None,
            extra_headers: Vec::new(),
            message: message_bytes.to_vec(),
        };
        let data = commit.to_bytes();
        writer.write(ObjectKind::Commit, &data, || Error::fatal("Cannot record working tree state"))
    }

    fn store_stash(session: &mut Session<'_, '_>, oid: &Oid, stash_msg: &[u8]) -> Result<bool> {
        let context = UpdateContext {
            repository: session.repository,
            environment: session.environment,
            odb: session.odb,
        };
        let update = RefUpdate {
            name: b"refs/stash".to_vec(),
            new: Some(NewValue::Oid(*oid)),
            old: None,
            symbolic: SymbolicPolicy::Replace,
            log: LogPolicy::Always,
            message: stash_msg.to_vec(),
        };
        Ok(session.refs.update(vec![update], &context).is_ok())
    }

    fn delete_ref(session: &mut Session<'_, '_>, name: &[u8]) -> Result<()> {
        if session.refs.read(name)?.is_none() {
            return Ok(());
        }
        let context = UpdateContext {
            repository: session.repository,
            environment: session.environment,
            odb: session.odb,
        };
        let update = RefUpdate {
            name: name.to_vec(),
            new: Some(NewValue::Deleted),
            old: None,
            symbolic: SymbolicPolicy::Replace,
            log: LogPolicy::Never,
            message: Vec::new(),
        };
        session.refs.update(vec![update], &context)?;
        Ok(())
    }

    fn has_changes(session: &Session<'_, '_>, index: &Index, worktree: &Worktree<'_>) -> Result<bool> {
        for entry in index.entries() {
            if entry.stage != Stage::Merged
                || entry.mode.is_directory()
                || entry.mode == Mode::GITLINK
                || entry.skip_worktree
            {
                continue;
            }
            match worktree.lstat(&entry.path) {
                Ok(meta) => {
                    let mut probe = entry.clone();
                    probe.skip_worktree = false;
                    if !worktree.matches(index, &probe, &meta, Trust::Files)? {
                        return Ok(true);
                    }
                }
                Err(error) if crate::index::is_missing(&error) => return Ok(true),
                Err(error) => {
                    return Err(Error::io(
                        "unable to stat",
                        Path::new(OsStr::from_bytes(&entry.path)),
                        &error,
                    ));
                }
            }
        }
        if index.version() == 0 && index.entries().is_empty() {
            return Ok(false);
        }
        let head = match session.refs.resolve(b"HEAD")? {
            Resolution::Found { oid, .. } => session.peel_commit(&oid, true)?,
            _ => None,
        };
        let head_tree = match head {
            Some(commit) => session.tree_of_commit(&commit)?,
            None => None,
        };
        let mut head_entries = tree_entry_map(session.odb, head_tree)?;
        for entry in index.entries() {
            if entry.mode.is_directory() {
                continue;
            }
            match head_entries.remove(&entry.path) {
                Some((mode, oid)) if mode == entry.mode && oid == entry.oid => {}
                _ => return Ok(true),
            }
        }
        Ok(!head_entries.is_empty())
    }

    fn build_worktree_tree(
        session: &Session<'_, '_>,
        index: &Index,
        head_entries: &BTreeMap<Vec<u8>, (Mode, Oid)>,
        writer: &loose::Writer<'_>,
    ) -> Result<Oid> {
        let worktree = Worktree::open(session.repository, session.environment, session.odb)?;
        let settings = Settings::from_config(&session.repository.config)?;
        let mut temp = index.clone();
        let entries: Vec<Entry> = index.entries().to_vec();
        for entry in entries {
            if entry.stage != Stage::Merged || entry.mode.is_directory() || entry.skip_worktree {
                continue;
            }
            if entry.mode == Mode::GITLINK {
                continue;
            }
            let head = head_entries.get(&entry.path);
            let state = match worktree.lstat(&entry.path) {
                Ok(meta) if meta.is_dir() => None,
                Ok(meta) => {
                    let mode = worktree.mode(Some(&entry), &meta);
                    let oid = worktree.hash_file(index, &entry.path, &meta, Storage::Write)?;
                    Some((mode, oid, meta))
                }
                Err(error) if crate::index::is_missing(&error) => None,
                Err(error) => {
                    return Err(Error::io(
                        "unable to stat",
                        Path::new(OsStr::from_bytes(&entry.path)),
                        &error,
                    ));
                }
            };
            let same_as_head = match (&state, head) {
                (Some((mode, oid, _)), Some((head_mode, head_oid))) => mode == head_mode && oid == head_oid,
                (None, None) => true,
                _ => false,
            };
            if same_as_head {
                continue;
            }
            match state {
                Some((mode, oid, meta)) => {
                    let updated = worktree.entry(&entry.path, mode, oid, &meta);
                    temp.add(updated, AddOptions { add: true, replace: true }, &settings)?;
                }
                None => temp.remove(&entry.path)?,
            }
        }
        let mut temp = temp;
        index_tree(&mut temp, session.odb, writer)?
            .ok_or_else(|| Error::fatal("Cannot save the current worktree state"))
    }

    fn reset_hard(session: &mut Session<'_, '_>, head_tree: Oid) -> Result<()> {
        let policy = WritePolicy::load(
            session.repository,
            session.environment,
            OsStr::from_bytes(&session.prefix),
            session.odb.notices(),
        )?;
        let lock = Lock::acquire(session.index_path, policy.lock_options())?;
        let mut index = Index::read_with_sparsity(
            session.repository,
            session.environment,
            session.odb,
            session.index_path,
            crate::index::FullIndex::NotRequired,
        )?;
        policy.prepare(&mut index)?;
        let settings = Settings::from_config(&session.repository.config)?;
        let unpack_options = UnpackOptions {
            merge: true,
            update: true,
            preserve_ignored: false,
            reset: Reset::ProtectUntracked,
            kind: Merge::OneWay,
            head_idx: 1,
            quiet: true,
            ..UnpackOptions::default()
        };
        let directory = session.repository.work_tree.as_deref().unwrap_or(session.workspace.directory);
        let shadow = super::without_submodule_recurse(session.repository, session.environment, directory)?;
        let repository = shadow.as_ref().unwrap_or(session.repository);
        if let Err(error) = unpack_trees(
            repository,
            session.environment,
            session.odb,
            &mut index,
            &[head_tree],
            &unpack_options,
            &settings,
        ) {
            let _ = error;
            return Err(Error::fatal("could not reset --hard"));
        }
        policy.mark_worktree_updated();
        let worktree = Worktree::open(session.repository, session.environment, session.odb)?;
        index.write(lock, &policy, &worktree, session.odb.notices(), || {
            Error::fatal("could not write index")
        })?;
        Ok(())
    }

    /// Upstream `create_autostash_ref` with `attempt_apply` false: saves the current changes
    /// into a stash commit under `refname`, then resets the worktree to HEAD.
    pub fn create_ref(
        session: &mut Session<'_, '_>,
        refname: &str,
        stash_msg: &[u8],
        silent: bool,
    ) -> Result<()> {
        let policy = WritePolicy::load(
            session.repository,
            session.environment,
            OsStr::from_bytes(&session.prefix),
            session.odb.notices(),
        )?;
        let lock = Lock::acquire(session.index_path, policy.lock_options())?;
        let mut index = Index::read_with_sparsity(
            session.repository,
            session.environment,
            session.odb,
            session.index_path,
            crate::index::FullIndex::NotRequired,
        )?;
        policy.prepare(&mut index)?;
        let worktree = Worktree::open(session.repository, session.environment, session.odb)?;
        let _ = index.refresh(&worktree, RefreshOptions { ignore_missing: true, ..RefreshOptions::default() })?;
        if !has_changes(session, &index, &worktree)? {
            index.write(lock, &policy, &worktree, session.odb.notices(), || {
                Error::fatal("could not write index")
            })?;
            return Ok(());
        }
        let head = match session.refs.resolve(b"HEAD")? {
            Resolution::Found { oid, .. } => session.peel_commit(&oid, true)?,
            _ => None,
        };
        let Some(head_oid) = head else {
            return Err(Error::fatal("Cannot autostash"));
        };
        let head_tree = session
            .tree_of_commit(&head_oid)?
            .ok_or_else(|| Error::fatal("Cannot autostash"))?;
        let branch_name: Vec<u8> = match session.refs.read(b"HEAD")? {
            Some(Target::Symbolic(path)) => path
                .strip_prefix(b"refs/heads/")
                .map(<[u8]>::to_vec)
                .unwrap_or_else(|| b"(no branch)".to_vec()),
            _ => b"(no branch)".to_vec(),
        };
        let head_short = session.names().abbreviate(&head_oid, None)?;
        let subject = match session.odb.read(&head_oid)? {
            Some(object) => match Commit::parse(&object.data, session.odb.hash()) {
                Ok(parsed) => super::switch::subject_line(&parsed.message),
                Err(_) => Vec::new(),
            },
            None => Vec::new(),
        };
        let mut msg = branch_name.clone();
        msg.extend_from_slice(b": ");
        msg.extend_from_slice(&head_short);
        if !subject.is_empty() {
            msg.push(b' ');
            msg.extend_from_slice(&subject);
        }
        let writer = loose::Writer::open(session.odb, &session.repository.config, session.environment)?;
        let mut index_copy = index.clone();
        let i_tree = index_tree(&mut index_copy, session.odb, &writer)?
            .ok_or_else(|| Error::fatal("Cannot save the current index state"))?;
        let mut index_msg = b"index on ".to_vec();
        index_msg.extend_from_slice(&msg);
        index_msg.push(b'\n');
        let i_commit = write_commit(session, &writer, i_tree, &[head_oid], &index_msg)?;
        let head_entries = tree_entry_map(session.odb, Some(head_tree))?;
        let w_tree = build_worktree_tree(session, &index, &head_entries, &writer)?;
        let mut w_msg = if stash_msg.is_empty() {
            b"WIP on ".to_vec()
        } else {
            b"On ".to_vec()
        };
        w_msg.extend_from_slice(&branch_name);
        w_msg.extend_from_slice(b": ");
        if stash_msg.is_empty() {
            w_msg.extend_from_slice(&head_short);
            if !subject.is_empty() {
                w_msg.push(b' ');
                w_msg.extend_from_slice(&subject);
            }
        } else {
            w_msg.extend_from_slice(stash_msg);
        }
        let w_commit = write_commit(session, &writer, w_tree, &[head_oid, i_commit], &w_msg)?;
        let context = UpdateContext {
            repository: session.repository,
            environment: session.environment,
            odb: session.odb,
        };
        let update = RefUpdate {
            name: refname.as_bytes().to_vec(),
            new: Some(NewValue::Oid(w_commit)),
            old: None,
            symbolic: SymbolicPolicy::Replace,
            log: LogPolicy::Never,
            message: Vec::new(),
        };
        session.refs.update(vec![update], &context)?;
        if !silent {
            let abbrev = session.names().abbreviate(&w_commit, None)?;
            let mut line = b"Created autostash: ".to_vec();
            line.extend_from_slice(&abbrev);
            line.push(b'\n');
            session.write_out(&line);
        }
        drop(index);
        drop(lock);
        reset_hard(session, head_tree)?;
        Ok(())
    }

    fn apply_oid(
        session: &mut Session<'_, '_>,
        options: &Options,
        stash_oid: &Oid,
        labels: &Labels<'_>,
    ) -> Result<ApplyResult> {
        let Some(commit) = session.odb.commit(stash_oid)? else { return Ok(ApplyResult::Error) };
        let Some(base_commit) = commit.parents.first().copied() else { return Ok(ApplyResult::Error) };
        let Some(b_tree) = session.tree_of_commit(&base_commit)? else { return Ok(ApplyResult::Error) };
        let w_tree = commit.tree;
        let policy = WritePolicy::load(
            session.repository,
            session.environment,
            OsStr::from_bytes(&session.prefix),
            session.odb.notices(),
        )?;
        let lock = Lock::acquire(session.index_path, policy.lock_options())?;
        let mut index = Index::read_with_sparsity(
            session.repository,
            session.environment,
            session.odb,
            session.index_path,
            crate::index::FullIndex::NotRequired,
        )?;
        policy.prepare(&mut index)?;
        let settings = Settings::from_config(&session.repository.config)?;
        let worktree = Worktree::open(session.repository, session.environment, session.odb)?;
        let _ = index.refresh(&worktree, RefreshOptions { ignore_missing: true, ..RefreshOptions::default() })?;
        if index.entries().iter().any(|entry| entry.stage != Stage::Merged) {
            drop(lock);
            return Ok(ApplyResult::Error);
        }
        let writer = loose::Writer::open(session.odb, &session.repository.config, session.environment)?;
        let mut tree_index = index.clone();
        let Some(c_tree) = index_tree(&mut tree_index, session.odb, &writer)? else {
            drop(lock);
            return Ok(ApplyResult::Error);
        };
        let mut ours_label = labels.ours.unwrap_or(b"Updated upstream").to_vec();
        let theirs_label = labels.theirs.unwrap_or(b"Stashed changes").to_vec();
        let base_label = labels.base.unwrap_or(b"Stash base").to_vec();
        if b_tree == c_tree {
            ours_label = b"Version stash was based on".to_vec();
        }
        if b_tree == w_tree {
            drop(lock);
            return Ok(ApplyResult::Clean);
        }
        let output = {
            let names = session.names();
            let base_hex = b_tree.to_string().into_bytes();
            let ours_hex = c_tree.to_string().into_bytes();
            let theirs_hex = w_tree.to_string().into_bytes();
            let mut merge_options = MergeOptions::default();
            if let Some(style) = options.conflict_style_name {
                merge_options.conflict_style = Some(style);
            }
            merge_ort::merge_tree(
                session.repository,
                session.environment,
                session.workspace.directory,
                session.odb,
                &names,
                &mut merge_options,
                Some(&base_hex),
                &ours_hex,
                &theirs_hex,
                true,
            )
        };
        let output = match output {
            Ok(output) => output,
            Err(_) => {
                drop(lock);
                return Ok(ApplyResult::Error);
            }
        };
        let Some(target_tree) = output.tree else {
            drop(lock);
            return Ok(ApplyResult::Error);
        };
        let reset_options = UnpackOptions {
            merge: true,
            update: true,
            preserve_ignored: false,
            reset: Reset::OverwriteUntracked,
            kind: Merge::OneWay,
            head_idx: 1,
            quiet: true,
            skip_unmerged: false,
            ..UnpackOptions::default()
        };
        let directory = session.repository.work_tree.as_deref().unwrap_or(session.workspace.directory);
        let shadow = super::without_submodule_recurse(session.repository, session.environment, directory)?;
        let unpack_repository = shadow.as_ref().unwrap_or(session.repository);
        if unpack_trees(
            unpack_repository,
            session.environment,
            session.odb,
            &mut index,
            &[target_tree],
            &reset_options,
            &settings,
        )
        .is_err()
        {
            drop(lock);
            return Ok(ApplyResult::Error);
        }
        policy.mark_worktree_updated();
        let style = super::paths::conflict_style(options, &session.repository.config);
        let result = if output.clean {
            for (path, mode, oid) in tree_entries(session.odb, c_tree)? {
                if mode == Mode::GITLINK || mode.is_directory() {
                    continue;
                }
                let entry = match worktree.lstat(&path) {
                    Ok(meta) if !meta.is_dir() => {
                        let seen_mode = worktree.mode(None, &meta);
                        let seen_oid = worktree.hash_file(&index, &path, &meta, Storage::HashOnly)?;
                        if seen_mode == mode && seen_oid == oid {
                            worktree.entry(&path, mode, oid, &meta)
                        } else {
                            Entry::new(path, Stage::Merged, mode, oid)
                        }
                    }
                    _ => Entry::new(path, Stage::Merged, mode, oid),
                };
                index.add(entry, AddOptions { add: true, replace: true }, &settings)?;
            }
            ApplyResult::Clean
        } else {
            let mut groups: Vec<(Vec<u8>, Vec<merge_ort::ConflictFile>)> = Vec::new();
            for conflict in &output.conflicted_files {
                if let Some((_, group)) = groups.iter_mut().find(|(path, _)| *path == conflict.path) {
                    group.push(conflict.clone());
                } else {
                    groups.push((conflict.path.clone(), vec![conflict.clone()]));
                }
            }
            for (path, group) in groups {
                index.remove(&path)?;
                let mut base_blob = None;
                let mut ours = None;
                let mut theirs = None;
                for conflict in &group {
                    let stage = match conflict.stage {
                        1 => Stage::Base,
                        2 => Stage::Ours,
                        3 => Stage::Theirs,
                        _ => Stage::Merged,
                    };
                    let entry = Entry::new(path.clone(), stage, conflict.mode, conflict.oid);
                    index.add(entry, AddOptions { add: true, replace: false }, &settings)?;
                    match stage {
                        Stage::Base => base_blob = Some(conflict.oid),
                        Stage::Ours => ours = Some((conflict.oid, conflict.mode)),
                        Stage::Theirs => theirs = Some(conflict.oid),
                        Stage::Merged => {}
                    }
                }
                if let (Some((ours_oid, ours_mode)), Some(theirs_oid)) = (ours, theirs) {
                    let base = match base_blob {
                        Some(oid) => super::paths::read_blob_mm(session, &oid)?,
                        None => Vec::new(),
                    };
                    let ours_bytes = super::paths::read_blob_mm(session, &ours_oid)?;
                    let theirs_bytes = super::paths::read_blob_mm(session, &theirs_oid)?;
                    let params = MergeParams {
                        style,
                        ..MergeParams::new(&base_label, &ours_label, &theirs_label)
                    };
                    let merged = crate::xmerge::merge(&base, &ours_bytes, &theirs_bytes, &params);
                    super::paths::write_worktree(session, &path, &merged.data, ours_mode)?;
                }
            }
            let merge_labels = [base_label.clone(), ours_label.clone(), theirs_label.clone()];
            super::write_merge_labels(session.repository, &merge_labels)?;
            ApplyResult::Conflict
        };
        let worktree = Worktree::open(session.repository, session.environment, session.odb)?;
        index.write(lock, &policy, &worktree, session.odb.notices(), || {
            Error::fatal("unable to write new index file")
        })?;
        Ok(result)
    }

    /// Upstream `apply_autostash_ref`.
    pub fn apply_ref(
        session: &mut Session<'_, '_>,
        options: &Options,
        refname: &str,
        labels: &Labels<'_>,
        stash_msg: &[u8],
    ) -> Result<ApplyResult> {
        let name = refname.as_bytes();
        let oid = match session.refs.read(name)? {
            None => return Ok(ApplyResult::Clean),
            Some(Target::Oid(oid)) => oid,
            Some(Target::Symbolic(_)) => {
                session.error_line(b"autostash reference is a symref");
                return Ok(ApplyResult::Error);
            }
            Some(Target::Broken) => return Ok(ApplyResult::Error),
        };
        let mut result = apply_oid(session, options, &oid, labels)?;
        if result == ApplyResult::Clean {
            session.write_err(b"Applied autostash.\n");
        } else if !store_stash(session, &oid, stash_msg)? {
            let text = message([&"cannot store " as _, &oid.to_string() as _]);
            session.error_line(&text);
            result = ApplyResult::Error;
        } else if result == ApplyResult::Conflict {
            session.write_err(
                b"Your local changes are stashed, however applying them\nresulted in conflicts.  You can either resolve the conflicts\nand then discard the stash with \"git stash drop\", or, if you\ndo not want to resolve them now, run \"git reset --hard\" and\napply the local changes later by running \"git stash pop\".\n",
            );
        } else {
            session.error_line(b"could not apply autostash; your changes are safe in the stash");
        }
        delete_ref(session, name)?;
        Ok(result)
    }

    /// Upstream `save_autostash_ref`.
    pub fn save_ref(session: &mut Session<'_, '_>, refname: &str) -> Result<()> {
        let name = refname.as_bytes();
        let oid = match session.refs.read(name)? {
            None => return Ok(()),
            Some(Target::Oid(oid)) => oid,
            Some(Target::Symbolic(_)) => {
                session.error_line(b"autostash reference is a symref");
                return Ok(());
            }
            Some(Target::Broken) => return Ok(()),
        };
        match store_stash(session, &oid, b"autostash")? {
            true => session.write_err(
                b"Autostash exists; creating a new stash entry.\nYour changes are safe in the stash.\nYou can run \"git stash pop\" or \"git stash drop\" at any time.\n",
            ),
            false => {
                let text = message([&"cannot store " as _, &oid.to_string() as _]);
                session.error_line(&text);
            }
        }
        delete_ref(session, name)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::parse_merge_labels;

    #[test]
    fn merge_labels_need_three_lines_and_ignore_the_rest() {
        assert_eq!(
            parse_merge_labels(b"base\nHEAD\nother\nextra\n"),
            Some([b"base".to_vec(), b"HEAD".to_vec(), b"other".to_vec()])
        );
        assert_eq!(
            parse_merge_labels(b"one\r\ntwo\r\nthree"),
            Some([b"one".to_vec(), b"two".to_vec(), b"three".to_vec()])
        );
        assert_eq!(parse_merge_labels(b"one\ntwo\n"), None);
        assert_eq!(parse_merge_labels(b""), None);
    }
}

/// Upstream `error` with a message; helper for paths that continue.
pub fn cat(parts: &[&[u8]]) -> Vec<u8> {
    parts.concat()
}

pub fn failed_status(message: Vec<u8>) -> Error {
    Error::Failed { message, status: 1 }
}

pub fn index_lock<'a>(session: &'a Session<'a, '_>, index: &mut Index) -> Result<(Lock, WritePolicy<'a>)> {
    let policy = WritePolicy::load(
        session.repository,
        session.environment,
        OsStr::from_bytes(&session.prefix),
        session.odb.notices(),
    )?;
    let lock = Lock::acquire(session.index_path, policy.lock_options())?;
    policy.prepare(index)?;
    Ok((lock, policy))
}

pub fn read_index(session: &Session<'_, '_>) -> Result<Index> {
    Index::read_with_sparsity(
        session.repository,
        session.environment,
        session.odb,
        session.index_path,
        crate::index::FullIndex::NotRequired,
    )
}
