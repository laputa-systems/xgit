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
        let advice = match Advice::load(self.environment, &self.repository.config) {
            Ok(advice) => advice,
            Err(_) => return,
        };
        if !advice.is_enabled(topic) {
            return;
        }
        self.flush_messages();
        let mut out = Vec::new();
        for line in text.strip_suffix(b"\n").unwrap_or(text).split(|&byte| byte == b'\n') {
            out.extend_from_slice(b"hint:");
            if !line.is_empty() {
                out.push(b' ');
            }
            out.extend_from_slice(line);
            out.push(b'\n');
        }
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
